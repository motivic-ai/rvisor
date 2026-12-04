use crate::harness::*;

#[test]
fn dir_lease_1000_creates_nested_subdirs_batch_cap_fsync_and_recall_v3() {
    let srv = MockVolumeServer::new(6);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(6, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 2048,
                max_batch_ops: 256,
                max_batch_age: Duration::from_secs(10),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(6, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_b.create(ROOT_INODE, "existing", 0o644, 0, 0).unwrap();

    // Acquire directory lease on ROOT_INODE.
    let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(dir_epoch));

    assert!(matches!(
        mount_a.symlink(ROOT_INODE, "existing", b"elsewhere", 0o777, 0, 0),
        Err(VolumeClientError::AlreadyExists(_))
    ));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);

    let log_start = srv.rpc_log().len();

    // Create 10 nested subdirectories + 1,000 files across them (1,010 namespace creates total),
    // writing data into the first 50 files locally before closing!
    let mut subdirs = Vec::new();
    for d in 0..10 {
        let sub = mount_a
            .mkdir(ROOT_INODE, &format!("pkg_{d}"), 0o755, 0, 0)
            .unwrap();
        subdirs.push(sub.inode);
        // Nested dir automatically inherits the root dir lease (`B:F15.2`).
        assert_eq!(mount_a.dir_lease(sub.inode), Some(dir_epoch));
    }

    let mut created_files = Vec::new();
    for i in 0..1000usize {
        let parent = subdirs[i % subdirs.len()];
        let f = mount_a
            .create(parent, &format!("mod_{i}.rs"), 0o644, 0, 0)
            .unwrap();
        if i < 50 {
            let h = mount_a.open(f.inode, OpenFlags::READ_WRITE).unwrap();
            let text = format!("// file {i}");
            mount_a.write(h, 0, text.as_bytes()).unwrap();
            mount_a.close(h).unwrap();
        }
        created_files.push((parent, f.inode, format!("mod_{i}.rs")));
    }

    // Verify ZERO per-file Create / Mkdir / AcquireLease / Publish RPCs!
    // Only bounded PublishDirBatch RPCs (1010 / 256 = 3 full batches flushed, 242 pending).
    let log = srv.rpc_log();
    let delta_log = &log[log_start..];
    for r in delta_log {
        assert!(
            matches!(r.request, VolumeRequest::PublishDirBatch { .. }),
            "unexpected non-batch RPC under directory lease: {:?}",
            r.request
        );
    }
    assert_eq!(
        delta_log.len(),
        3,
        "expected exactly 3 bounded PublishDirBatch RPCs for 1,010 creates with max_batch_ops=256"
    );
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 1010 - 3 * 256);

    // Local lookup and readdir see unpublished nested files immediately with ZERO RPCs.
    let rpcs_before_local_lookup = srv.rpc_count();
    let (last_parent, last_ino, ref last_name) = created_files[999];
    assert_eq!(
        mount_a.lookup(last_parent, last_name).unwrap().inode,
        last_ino
    );
    assert_eq!(srv.rpc_count(), rpcs_before_local_lookup);

    // SQLite journal requirement (`B:F15.2`): fsync on a newly created unpublished file MUST
    // flush its creation batch immediately so Mount B can see and read it!
    let journal = mount_a
        .create(subdirs[0], "sqlite-journal", 0o644, 0, 0)
        .unwrap();
    let hj = mount_a.open(journal.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(hj, 0, b"rollback-journal-page").unwrap();
    mount_a.fsync(hj).unwrap();
    mount_a.close(hj).unwrap();

    // `sqlite-journal` is immediately committed on the service (while Mount A still holds the dir
    // lease, Mount B's Lookup sees DirLeasePendingRecall, and Mount B can read the flushed inode).
    assert_eq!(
        srv.lookup_child(subdirs[0], "sqlite-journal"),
        Some(journal.inode)
    );
    assert!(matches!(
        mount_b.lookup(subdirs[0], "sqlite-journal"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            ..
        })
    ));
    let hjb = mount_b.open(journal.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hjb, 0, 64).unwrap(), b"rollback-journal-page");
    mount_b.close(hjb).unwrap();

    // Create one more file, unlink locally, then trigger handle_dir_recall!
    let temp = mount_a
        .create(subdirs[1], "ephemeral.tmp", 0o644, 0, 0)
        .unwrap();
    mount_a.unlink(subdirs[1], "ephemeral.tmp", false).unwrap();
    let extra = mount_a
        .create(subdirs[2], "final.txt", 0o644, 0, 0)
        .unwrap();
    let _ = temp;

    let before = srv.rpc_count();
    for (name, target) in [
        ("launcher", b"mod_0.rs".as_slice()),
        ("dangling", b"../../x"),
    ] {
        mount_a
            .symlink(subdirs[0], name, target, 0o777, 0, 0)
            .unwrap();
        assert_eq!(
            mount_a
                .lookup(subdirs[0], name)
                .unwrap()
                .symlink_target
                .as_deref(),
            Some(target)
        );
    }
    assert_eq!(srv.rpc_count(), before);

    let recall_out = mount_a.handle_dir_recall(ROOT_INODE, dir_epoch).unwrap();
    assert_eq!(
        recall_out,
        DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
            ops_flushed: 5,
        }
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(mount_a.dir_lease(subdirs[0]).is_none());

    for (name, target) in [
        ("launcher", b"mod_0.rs".as_slice()),
        ("dangling", b"../../x"),
    ] {
        let attr = mount_b.lookup(subdirs[0], name).unwrap();
        assert_eq!(attr.kind, FileKind::Symlink);
        assert_eq!(attr.symlink_target.as_deref(), Some(target));
    }

    // Mount B sees `sqlite-journal`, `final.txt`, sees `ephemeral.tmp` gone, and reads file #0!
    assert_eq!(
        mount_b.lookup(subdirs[0], "sqlite-journal").unwrap().inode,
        journal.inode
    );
    assert_eq!(
        mount_b.lookup(subdirs[2], "final.txt").unwrap().inode,
        extra.inode
    );
    assert!(matches!(
        mount_b.lookup(subdirs[1], "ephemeral.tmp"),
        Err(VolumeClientError::NotFound(_))
    ));
    let f0 = mount_b.lookup(subdirs[0], "mod_0.rs").unwrap();
    let hf0 = mount_b.open(f0.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hf0, 0, 32).unwrap(), b"// file 0");
    mount_b.close(hf0).unwrap();
}

#[test]
fn long_symlink_batches_fit_pager_frames_and_survive_recall() {
    let server = MockVolumeServer::new(61);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 1), PlacementEpoch(1)),
        server.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let dir = mount.mkdir(ROOT_INODE, "links", 0o755, 0, 0).unwrap().inode;
    let target = vec![0xfe; 4095];
    for n in 0..60 {
        mount
            .symlink(dir, &n.to_string(), &target, 0o777, 0, 0)
            .unwrap();
    }
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    let mut links = 0;
    for envelope in server.rpc_log() {
        if let VolumeRequest::PublishDirBatch { ops, .. } = &envelope.request {
            links += ops
                .iter()
                .filter(|op| matches!(op, DirBatchOp::Symlink { .. }))
                .count();
            assert!(
                rvisor_warden_volume::VolumeMessage::Request(VolumeRequestEnvelope {
                    session_id: envelope._session_id,
                    seq: envelope.seq,
                    request: envelope.request
                })
                .encode_frame(1)
                .unwrap()
                .len()
                    <= 120 * 1024
            );
        }
    }
    assert_eq!(links, 60);
    assert_eq!(
        mount.lookup(dir, "59").unwrap().symlink_target,
        Some(target)
    );
}

#[test]
fn dir_lease_max_batch_age_triggers_flush() {
    let srv = MockVolumeServer::new(61);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 128,
                max_batch_ops: 100,
                max_batch_age: Duration::from_millis(20),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.create(ROOT_INODE, "old.txt", 0o644, 0, 0).unwrap();
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);

    thread::sleep(Duration::from_millis(30));

    // Next create observes batch age >= max_batch_age and flushes `old.txt` first!
    mount.create(ROOT_INODE, "new.txt", 0o644, 0, 0).unwrap();
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);

    // `old.txt` is now committed on the service while `new.txt` is still in the new batch.
    assert!(srv.lookup_child(ROOT_INODE, "old.txt").is_some());
    assert!(srv.lookup_child(ROOT_INODE, "new.txt").is_none());
    let reader_mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(matches!(
        reader_mount.lookup(ROOT_INODE, "old.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            ..
        })
    ));
    let _ = mount.poll_and_handle_recalls(true).unwrap();
    assert!(reader_mount.lookup(ROOT_INODE, "old.txt").is_ok());
    assert!(reader_mount.lookup(ROOT_INODE, "new.txt").is_ok());
}

#[test]
fn dir_lease_inode_range_replenishment_on_nested_subdir() {
    let srv = MockVolumeServer::new(13);
    let blobs = MockBlobStore::new();

    // Small reserved_ino_count=16 forces multiple replenishments while creating 40 files in a nested subdir!
    let mount = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 16,
                max_batch_ops: 32,
                max_batch_age: Duration::from_secs(10),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub = mount.mkdir(ROOT_INODE, "nested", 0o755, 0, 0).unwrap();

    let log_start = srv.rpc_log().len();
    for i in 0..40usize {
        mount
            .create(sub.inode, &format!("f_{i}.txt"), 0o644, 0, 0)
            .unwrap();
    }
    mount.flush_dir_batch(sub.inode).unwrap();

    // Ensure ZERO individual unbatched `VolumeRequest::Create` RPCs were emitted!
    let log = srv.rpc_log();
    for r in &log[log_start..] {
        assert!(
            !matches!(r.request, VolumeRequest::Create { .. }),
            "replenished nested subdir must keep using batched dir leases, got {:?}",
            r.request
        );
    }
    assert_eq!(mount.readdir(sub.inode).unwrap().len(), 40);
}

#[test]
fn cross_lease_dir_rename_detaches_nested_subtree_from_old_root() {
    let srv = MockVolumeServer::new(16);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(16, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(16, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create sibling directories: `/leased`, `/outside`, and `/leased2`.
    let leased = mount_a.mkdir(ROOT_INODE, "leased", 0o755, 0, 0).unwrap();
    let outside = mount_a.mkdir(ROOT_INODE, "outside", 0o755, 0, 0).unwrap();
    let leased2 = mount_a.mkdir(ROOT_INODE, "leased2", 0o755, 0, 0).unwrap();

    // Mount A acquires a dir lease on `/leased` only (not `/outside`).
    mount_a.acquire_dir_lease(leased.inode).unwrap();

    // Create nested subtree `/leased/a/b/c.txt` and `/leased/a/root_file.txt`.
    let dir_a = mount_a.mkdir(leased.inode, "a", 0o755, 0, 0).unwrap();
    let dir_b = mount_a.mkdir(dir_a.inode, "b", 0o755, 0, 0).unwrap();
    let file_c = mount_a.create(dir_b.inode, "c.txt", 0o644, 0, 0).unwrap();
    let hc = mount_a.open(file_c.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(hc, 0, b"v1").unwrap();
    mount_a.close(hc).unwrap();
    let _root_file = mount_a
        .create(dir_a.inode, "root_file.txt", 0o644, 0, 0)
        .unwrap();

    // Flush `/leased` so `a` and `b` transition from unpublished to `complete_dirs`.
    mount_a.flush_dir_batch(leased.inode).unwrap();

    // Rename `/leased/a` out of `/leased` into unleased `/outside/a`.
    mount_a
        .rename(leased.inode, "a", outside.inode, "a")
        .unwrap();
    assert!(matches!(
        mount_a.lookup(leased.inode, "a"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Mount B modifies the now-unleased subtree `/outside/a/b` without recalling `/leased`.
    let file_d = mount_b.create(dir_b.inode, "d.txt", 0o644, 0, 0).unwrap();
    let hd = mount_b.open(file_d.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(hd, 0, b"from-b").unwrap();
    mount_b.close(hd).unwrap();

    let hc_b = mount_b.open(file_c.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(hc_b, 0, b"v2-from-b").unwrap();
    mount_b.close(hc_b).unwrap();

    mount_b.unlink(dir_a.inode, "root_file.txt", false).unwrap();

    // Mount A (still holding `/leased`'s dir lease!) MUST see Mount B's changes in `a` and `b`:
    // zero stale `complete_dirs`, zero misrouted `dir_to_root`, zero stale `local_entries`.
    let looked_d = mount_a.lookup(dir_b.inode, "d.txt").unwrap();
    assert_eq!(looked_d.inode, file_d.inode);

    let b_entries: Vec<String> = mount_a
        .readdir(dir_b.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(b_entries, vec!["c.txt".to_owned(), "d.txt".to_owned()]);

    let hc_a = mount_a.open(file_c.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(hc_a, 0, 32).unwrap(), b"v2-from-b");
    mount_a.close(hc_a).unwrap();

    assert!(matches!(
        mount_a.lookup(dir_a.inode, "root_file.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    let a_entries: Vec<String> = mount_a
        .readdir(dir_a.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(a_entries, vec!["b".to_owned()]);

    // Also verify cross-lease rename between TWO distinct dir leases (`/leased` -> `/leased2`)
    // detaches the moved subtree from `/leased` and does NOT mark it `complete_dirs` under `/leased2`.
    mount_a.acquire_dir_lease(leased2.inode).unwrap();
    let dir_x = mount_a.mkdir(leased.inode, "x", 0o755, 0, 0).unwrap();
    let dir_y = mount_a.mkdir(dir_x.inode, "y", 0o755, 0, 0).unwrap();
    mount_a.flush_dir_batch(leased.inode).unwrap();
    mount_a
        .rename(leased.inode, "x", leased2.inode, "x")
        .unwrap();

    // Mount B creates `/leased2/x/y/z.txt` (server recalls `/leased2` or updates directly);
    // Mount A must see `z.txt` when looking up `dir_y`.
    let file_z = mount_b.create(dir_y.inode, "z.txt", 0o644, 0, 0).unwrap();
    assert_eq!(
        mount_a.lookup(dir_y.inode, "z.txt").unwrap().inode,
        file_z.inode
    );

    // Same-lease rename (`/leased/m1/sub` -> `/leased/m2/sub`) keeps `complete_dirs` consistent.
    let m1 = mount_a.mkdir(leased.inode, "m1", 0o755, 0, 0).unwrap();
    let m2 = mount_a.mkdir(leased.inode, "m2", 0o755, 0, 0).unwrap();
    let sub = mount_a.mkdir(m1.inode, "sub", 0o755, 0, 0).unwrap();
    let leaf = mount_a.create(sub.inode, "leaf.txt", 0o644, 0, 0).unwrap();
    mount_a.rename(m1.inode, "sub", m2.inode, "sub").unwrap();
    assert!(matches!(
        mount_a.lookup(m1.inode, "sub"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert_eq!(mount_a.lookup(m2.inode, "sub").unwrap().inode, sub.inode);
    assert_eq!(
        mount_a.lookup(sub.inode, "leaf.txt").unwrap().inode,
        leaf.inode
    );
}

#[test]
fn post_flush_unlink_and_rmdir_in_complete_dir_rejects_missing_without_poisoning_batch() {
    let srv = MockVolumeServer::new(17);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(17, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(17, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();

    // Create nested subdir `sub`, empty subdir `sub/empty_sub`, and two files inside `sub`.
    let sub = mount_a.mkdir(ROOT_INODE, "sub", 0o755, 0, 0).unwrap();
    let _empty_sub = mount_a.mkdir(sub.inode, "empty_sub", 0o755, 0, 0).unwrap();
    let _keep = mount_a.create(sub.inode, "keep.txt", 0o644, 0, 0).unwrap();
    let _remove_me = mount_a
        .create(sub.inode, "remove_me.txt", 0o644, 0, 0)
        .unwrap();

    // Intermediate flush: `sub` and `empty_sub` are now published (`complete_dirs`, no longer
    // in `unpublished_dirs`).
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();

    // Nonexistent unlink & rmdir inside `complete_dirs` parent MUST fail locally with NotFound
    // and MUST NOT queue a failing `DirBatchOp::Unlink` that poisons the next batch.
    assert!(matches!(
        mount_a.unlink(sub.inode, "does-not-exist", false),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.unlink(sub.inode, "does-not-exist-dir", true),
        Err(VolumeClientError::NotFound(_))
    ));
    // Kind & non-empty validation on `complete_dirs` entries.
    assert!(matches!(
        mount_a.unlink(sub.inode, "keep.txt", true),
        Err(VolumeClientError::NotDir(_))
    ));
    assert!(matches!(
        mount_a.unlink(sub.inode, "empty_sub", false),
        Err(VolumeClientError::IsDir(_))
    ));
    assert!(matches!(
        mount_a.unlink(ROOT_INODE, "sub", true),
        Err(VolumeClientError::NotEmpty(_))
    ));

    // Deleting an existing entry in a `complete_dirs` directory succeeds locally and is
    // immediately reflected in `lookup` and `readdir`.
    mount_a.unlink(sub.inode, "remove_me.txt", false).unwrap();
    assert!(matches!(
        mount_a.lookup(sub.inode, "remove_me.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    mount_a.unlink(sub.inode, "empty_sub", true).unwrap();
    assert!(matches!(
        mount_a.lookup(sub.inode, "empty_sub"),
        Err(VolumeClientError::NotFound(_))
    ));

    let local_names: Vec<String> = mount_a
        .readdir(sub.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(local_names, vec!["keep.txt".to_owned()]);

    // Subsequent create + flush MUST commit cleanly with zero error.
    let after = mount_a.create(sub.inode, "after.txt", 0o644, 0, 0).unwrap();
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    let dir_ep = mount_a.dir_lease(ROOT_INODE).unwrap();
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, dir_ep).unwrap(),
        DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_ep,
            ops_flushed: 0,
        }
    );

    // Verify server state via second mount: `keep.txt` and `after.txt` exist; deleted entries gone.
    let server_names: Vec<String> = mount_b
        .readdir(sub.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        server_names,
        vec!["after.txt".to_owned(), "keep.txt".to_owned()]
    );
    assert_eq!(
        mount_b.lookup(sub.inode, "after.txt").unwrap().inode,
        after.inode
    );
}

#[test]
fn dir_recall_release_timeout_before_and_after_commit_drops_lease_and_retries() {
    let srv = MockVolumeServer::new(202);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(202, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(202, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    for (case_idx, fault_mode) in [FaultMode::AfterApply, FaultMode::BeforeApply]
        .into_iter()
        .enumerate()
    {
        let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let batched_name = format!("batched_{case_idx}.txt");
        mount_a
            .create(ROOT_INODE, &batched_name, 0o644, 0, 0)
            .unwrap();

        srv.queue_recall(
            job_a,
            RecallNotice::DirRecall {
                volume_id: 202,
                dir_inode: ROOT_INODE,
                epoch: dir_ep,
                reason: RecallReason::DirMutation,
            },
        );
        transport_a
            .state
            .lock()
            .unwrap()
            .release_dir_faults
            .push_back((fault_mode, VolumeClientError::Timeout));

        // Poll drains recall, flushes batched_name, and times out on ReleaseDirLease.
        assert_eq!(
            mount_a.poll_and_handle_recalls(true),
            Err(VolumeClientError::Timeout)
        );
        assert!(
            mount_a.dir_lease(ROOT_INODE).is_none(),
            "dir lease must be unusable immediately after ReleaseDirLease attempt (case {case_idx})"
        );
        assert!(mount_a.session().held_leases().is_empty());

        // Subsequent create must go directly to the service (NOT locally batched against dead lease).
        let log_start = srv.rpc_log().len();
        let direct_name = format!("direct_{case_idx}.txt");
        mount_a
            .create(ROOT_INODE, &direct_name, 0o644, 0, 0)
            .unwrap();
        assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
        assert!(
            srv.rpc_log()[log_start..].iter().any(
                |r| matches!(&r.request, VolumeRequest::Create { name, .. } if name == &direct_name)
            ),
            "create after failed ReleaseDirLease must issue Create RPC to service (case {case_idx})"
        );
        match fault_mode {
            FaultMode::AfterApply => {
                assert!(mount_b.lookup(ROOT_INODE, &direct_name).is_ok());
            }
            FaultMode::BeforeApply => {
                assert_eq!(
                    mount_b.lookup(ROOT_INODE, &direct_name),
                    Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: ROOT_INODE,
                        holder_job_id: job_a,
                    })
                );
                assert!(mount_a.lookup(ROOT_INODE, &direct_name).is_ok());
            }
        }

        // Next poll retries ReleaseDirLease (StaleLeaseEpoch on AfterApply, Unit on BeforeApply),
        // freeing the lease on the server and stopping PollRecalls.
        let polls_before = count_poll_recalls_on(&srv);
        assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
        assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
        assert!(mount_b.lookup(ROOT_INODE, &direct_name).is_ok());
        assert_eq!(count_poll_recalls_on(&srv), polls_before);
        assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
        assert_eq!(count_poll_recalls_on(&srv), polls_before);
    }
}

#[test]
fn concurrent_acquire_dir_lease_racing_release_dir_lease_gets_new_epoch_and_keeps_create() {
    let srv = MockVolumeServer::new(215);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(215, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(215, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();

    // First, the recall's ReleaseDirLease(D1) times out BeforeApply, finishing the active recall
    // with PendingRelease::Dir(D1) recorded. Then Stage 1 of poll_and_handle_recalls retries
    // ReleaseDirLease(D1) while a concurrent acquire_dir_lease races it at on_before_release_dir.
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

    let mount_hook = Arc::clone(&mount);
    let hook_epoch = Arc::new(Mutex::new(None));
    let hook_epoch_clone = Arc::clone(&hook_epoch);
    transport.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let d2 = mount_hook.acquire_dir_lease(ROOT_INODE).unwrap();
        mount_hook
            .create(ROOT_INODE, "kept_after_race.txt", 0o644, 0, 0)
            .unwrap();
        *hook_epoch_clone.lock().unwrap() = Some(d2);
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());

    let d2 = hook_epoch
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must have run");
    assert_ne!(
        d2, d1,
        "concurrent acquire_dir_lease racing ReleaseDirLease must get a newer epoch"
    );
    assert!(d2 > d1);

    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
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
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == ROOT_INODE
            )
        })
        .expect("AcquireDirLease must follow ReleaseDirLease(D1)");
    assert!(first_rel_idx < acq_idx);

    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert_eq!(srv.dir_lease_epoch(ROOT_INODE, job), Some(d2));

    // The local create buffered under D2 must flush cleanly to the service (not lost!).
    assert_eq!(mount.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
    assert!(!srv.has_dir_lease(ROOT_INODE, job));
    assert!(mount_b.lookup(ROOT_INODE, "kept_after_race.txt").is_ok());
}

#[test]
fn publish_dir_batch_timeout_during_poll_recall_retries_and_preserves_creates() {
    let srv = MockVolumeServer::new(217);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(217, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(217, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_a
        .create(ROOT_INODE, "batch_1.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(ROOT_INODE, "batch_2.txt", 0o644, 0, 0)
        .unwrap();

    // Mount B's lookup conflicts with Mount A's dir lease and queues DirRecall on the service.
    assert_eq!(
        mount_b.lookup(ROOT_INODE, "batch_1.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            holder_job_id: job_a,
        })
    );

    // Inject one Timeout before apply on PublishDirBatch.
    transport_a
        .state
        .lock()
        .unwrap()
        .publish_dir_batch_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll drains DirRecall from service and fails on PublishDirBatch.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));

    // Next poll retries the re-deferred DirRecall, publishes both creates, releases the dir lease,
    // and stops polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_ep,
            ops_flushed: 2,
        })]
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(mount_b.lookup(ROOT_INODE, "batch_1.txt").is_ok());
    assert!(mount_b.lookup(ROOT_INODE, "batch_2.txt").is_ok());

    let polls_after = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after);

    // Termination check: if PublishDirBatch fails and the service revokes the dir lease before
    // retry, the next poll returns Revoked and stops polling.
    let dir_ep2 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_a
        .create(ROOT_INODE, "batch_3.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 217,
            dir_inode: ROOT_INODE,
            epoch: dir_ep2,
            reason: RecallReason::DirMutation,
        },
    );
    transport_a
        .state
        .lock()
        .unwrap()
        .publish_dir_batch_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    srv.force_revoke_dir_lease(ROOT_INODE);

    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        revoked,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_ep2,
        })]
    );
    let polls_done = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_done);
}

#[test]
fn failing_file_recall_does_not_starve_dir_recall_or_poll_recalls() {
    let srv = MockVolumeServer::new(220);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(220, job_a, PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(220, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create f1 at version 1, f3 for PollRecalls, and dir2 for the healthy directory recall.
    let f1 = mount_a
        .create(ROOT_INODE, "conflict_head.txt", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h_init, 0, b"v1-base").unwrap();
    mount_a.close(h_init).unwrap();

    let dir2 = mount_b
        .mkdir(ROOT_INODE, "healthy_dir", 0o755, 0, 0)
        .unwrap();
    let f3 = mount_a
        .create(ROOT_INODE, "polled_file.txt", 0o644, 0, 0)
        .unwrap();

    // Mount A dirties f1 at base_version=1 under SharedWrite, then Mount B publishes version 2
    // so Mount A's publish of f1 fails with ExtentVersionConflict every time under FailClosed.
    let h1 = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(f1.inode).unwrap();
    mount_a.write(h1, 0, b"a-stale-write").unwrap();

    let hb1 = mount_b.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(hb1, 0, b"b-v2-write").unwrap();
    mount_b.close(hb1).unwrap();

    // Healthy directory lease on dir2 with batched creates, plus a healthy exclusive file lease f3.
    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    mount_a
        .create(dir2.inode, "batched_a.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(dir2.inode, "batched_b.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir2.inode), 2);

    let h3 = mount_a.open(f3.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount_a.file_lease(f3.inode).unwrap();
    mount_a.write(h3, 0, b"f3-from-poll").unwrap();

    // Queue failing FileRecall(f1, e1) AHEAD of healthy DirRecall(dir2, d2), and queue
    // FileRecall(f3, e3) on the service so it is only discovered via PollRecalls.
    transport_a.state.lock().unwrap().pushed_recalls.extend([
        RecallNotice::FileRecall {
            volume_id: 220,
            inode: f1.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
        RecallNotice::DirRecall {
            volume_id: 220,
            dir_inode: dir2.inode,
            epoch: d2,
            reason: RecallReason::DirMutation,
        },
    ]);
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 220,
            inode: f3.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    let polls_before = count_poll_recalls_on(&srv);
    let err = mount_a.poll_and_handle_recalls(true).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 1,
                actual: 2,
            } if inode == f1.inode
        ),
        "expected ExtentVersionConflict from failing file recall, got {err:?}"
    );

    // Healthy DirRecall behind the failing FileRecall MUST have completed in the same call.
    assert!(
        mount_a.dir_lease(dir2.inode).is_none(),
        "healthy DirRecall must complete even when an earlier FileRecall failed"
    );
    assert!(!srv.has_dir_lease(dir2.inode, job_a));
    assert_eq!(mount_a.pending_dir_ops(dir2.inode), 0);
    assert!(mount_b.lookup(dir2.inode, "batched_a.txt").is_ok());
    assert!(mount_b.lookup(dir2.inode, "batched_b.txt").is_ok());

    // PollRecalls MUST have been sent in that same call, handling f3's recall too.
    assert_eq!(
        count_poll_recalls_on(&srv),
        polls_before + 1,
        "PollRecalls must still run in the same poll_and_handle_recalls(true) call"
    );
    assert!(mount_a.file_lease(f3.inode).is_none());
    assert!(!srv.has_file_lease(f3.inode, job_a));
    let hb3 = mount_b.open(f3.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb3, 0, 64).unwrap(), b"f3-from-poll");
    mount_b.close(hb3).unwrap();

    // The failed FileRecall(f1, e1) is still deferred and does not starve a subsequent recall.
    let d3 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    mount_a
        .create(dir2.inode, "batched_c.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 220,
            dir_inode: dir2.inode,
            epoch: d3,
            reason: RecallReason::DirMutation,
        },
    );
    let err2 = mount_a.poll_and_handle_recalls(true).unwrap_err();
    assert!(matches!(
        err2,
        VolumeClientError::ExtentVersionConflict { inode, .. } if inode == f1.inode
    ));
    assert!(mount_a.dir_lease(dir2.inode).is_none());
    assert!(mount_b.lookup(dir2.inode, "batched_c.txt").is_ok());

    // Once the service revokes f1, the still-deferred FileRecall finishes cleanly.
    srv.force_revoke_file_lease(f1.inode, job_a);
    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        revoked.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::RevokedPreservedDirty { inode, epoch, .. })]
            if *inode == f1.inode && *epoch == e1
    ));

    mount_a.close(h3).unwrap();
    let _ = mount_a.close(h1);
}

#[test]
fn recall_retry_limit_gives_up_file_and_dir_leases_on_persistent_blob_io() {
    let srv = MockVolumeServer::new(221);
    let blobs = MockBlobStore::new();
    let uploader = FailingBlobUploader::new(Arc::clone(&blobs));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(221, job_a, PlacementEpoch(1)).with_recall_retry_limit(3),
        Arc::clone(&srv),
        Arc::clone(&uploader),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: File recall with persistent BlobIo before any metadata request ---
    let file = mount_a
        .create(ROOT_INODE, "blob_fail_file.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    let payload = b"dirty-bytes-preserved-on-giveup";
    mount_a.write(hw, 0, payload).unwrap();

    uploader.set_fail_uploads(true);
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 221,
            inode: file.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    // Calls 1 and 2 fail with BlobIo and keep the notice deferred.
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e1))
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e1))
    );

    // Call 3 hits recall_retry_limit (3): gives up the lease as revoked, sends ReleaseLease,
    // preserves dirty pages, drops the notice, and reports RevokedPreservedDirty.
    let log_before_giveup = srv.rpc_log().len();
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(
            FileRecallOutcome::RevokedPreservedDirty {
                inode: file.inode,
                epoch: e1,
                preserved_dirty_bytes: payload.len() as u64,
                preserved_dirty_pages: 1,
            }
        )]
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(mount_a.is_lease_revoked(file.inode));
    assert_eq!(mount_a.dirty_bytes(file.inode), payload.len() as u64);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert!(srv.rpc_log()[log_before_giveup..].iter().any(|r| matches!(
        r.request,
        VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
    )));

    // Next call sends zero PollRecalls and returns Ok([]).
    let polls_after_file = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file);

    // Also verify the case where the service already revoked the file lease before give-up
    // (ReleaseLease returns StaleLeaseEpoch).
    let file2 = mount_a
        .create(ROOT_INODE, "blob_fail_file2.txt", 0o644, 0, 0)
        .unwrap();
    let hw2 = mount_a
        .open(file2.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e2) = mount_a.file_lease(file2.inode).unwrap();
    mount_a.write(hw2, 0, payload).unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 221,
            inode: file2.inode,
            epoch: e2,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    srv.force_revoke_file_lease(file2.inode, job_a);
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(
            FileRecallOutcome::RevokedPreservedDirty {
                inode: file2.inode,
                epoch: e2,
                preserved_dirty_bytes: payload.len() as u64,
                preserved_dirty_pages: 1,
            }
        )]
    );
    assert!(mount_a.file_lease(file2.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(file2.inode), payload.len() as u64);
    let polls_after_file2 = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file2);

    // --- Part 2: Directory recall with persistent BlobIo before any metadata request ---
    let d1 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let lost_file = mount_a
        .create(ROOT_INODE, "lost_batched.txt", 0o644, 0, 0)
        .unwrap();
    let h_lost = mount_a
        .open(lost_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_lost, 0, b"batched-file-payload").unwrap();
    let _lost_sub = mount_a
        .mkdir(ROOT_INODE, "lost_subdir", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 2);

    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 221,
            dir_inode: ROOT_INODE,
            epoch: d1,
            reason: RecallReason::DirMutation,
        },
    );

    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(d1));
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(d1));

    let log_before_dir_giveup = srv.rpc_log().len();
    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        dir_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: d1,
        })]
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(!mount_a.is_unpublished_dir_file(lost_file.inode));
    assert!(mount_a.session().held_leases().is_empty());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(
        srv.rpc_log()[log_before_dir_giveup..]
            .iter()
            .any(|r| matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            ))
    );

    // Next call sends zero PollRecalls and returns Ok([]).
    let polls_after_dir = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_dir);

    // Unpublished directory batch was discarded (matching stale-epoch path): guest sees NotFound
    // when looking up or accessing the unpublished file/subdir on the service.
    assert!(matches!(
        mount_a.lookup(ROOT_INODE, "lost_batched.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.lookup(ROOT_INODE, "lost_subdir"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.getattr(lost_file.inode),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.close(h_lost),
        Err(VolumeClientError::NotFound(_))
    ));
    let _ = mount_a.close(hw);
    let _ = mount_a.close(hw2);
}

#[test]
fn acquire_nested_dir_lease_flushes_pending_ancestor_release_first() {
    let srv = MockVolumeServer::new(222);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(222, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(222, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: Single-threaded pending ReleaseDirLease(ROOT_INODE) ---
    let d1 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub1 = mount_a.mkdir(ROOT_INODE, "sub1", 0o755, 0, 0).unwrap();

    // Recall flushes sub1 into root's nested_dirs on the mock, then ReleaseDirLease times out
    // BeforeApply, leaving PendingRelease::Dir(ROOT_INODE, d1).
    transport_a
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, d1),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(srv.dir_lease_owner(sub1.inode), Some(ROOT_INODE));

    let log_start = srv.rpc_log().len();
    let d2 = mount_a.acquire_dir_lease(sub1.inode).unwrap();
    // Run poll_and_handle_recalls(true) so any unflushed ReleaseDirLease(ROOT_INODE, d1) would
    // run now and corrupt dir_lease_owner_by_inode[sub1] if the order had been wrong.
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());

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
        .expect("ReleaseDirLease(ROOT_INODE, d1) must reach the mock");
    let acq_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == sub1.inode
            )
        })
        .expect("AcquireDirLease(sub1) must reach the mock");
    assert!(
        rel_idx < acq_idx,
        "ReleaseDirLease(ROOT_INODE, d1) must commit BEFORE AcquireDirLease(sub1)"
    );
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(srv.dir_lease_epoch(sub1.inode, job_a), Some(d2));
    assert_eq!(
        srv.dir_lease_owner(sub1.inode),
        Some(sub1.inode),
        "mock dir_lease_owner_by_inode[sub1] must remain intact"
    );
    assert_eq!(
        mount_b.lookup(sub1.inode, "anything"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub1.inode,
            holder_job_id: job_a,
        }),
        "contending lookup on sub1 must still observe Mount A's active lease on sub1"
    );
    let part1_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        part1_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: sub1.inode,
            epoch: d2,
            ops_flushed: 0,
        })]
    );

    // --- Part 2: Concurrent form with hook just before ReleaseDirLease is sent ---
    let d3 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub2 = mount_a.mkdir(ROOT_INODE, "sub2", 0o755, 0, 0).unwrap();

    // Leave ReleaseDirLease(ROOT_INODE, d3) pending so Stage 1 of poll_and_handle_recalls retries
    // it without an active recall guard, then race acquire_dir_lease(sub2) at on_before_release_dir.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, d3),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(srv.dir_lease_owner(sub2.inode), Some(ROOT_INODE));

    let mount_a_hook = Arc::clone(&mount_a);
    let sub2_ino = sub2.inode;
    let hook_epoch = Arc::new(Mutex::new(None));
    let hook_epoch_clone = Arc::clone(&hook_epoch);
    transport_a.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let ep = mount_a_hook.acquire_dir_lease(sub2_ino).unwrap();
        *hook_epoch_clone.lock().unwrap() = Some(ep);
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());

    let d4 = hook_epoch
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must have run");
    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d3
            )
        })
        .expect("ReleaseDirLease(ROOT_INODE, d3) must reach the mock");
    let acq_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == sub2.inode
            )
        })
        .expect("AcquireDirLease(sub2) must reach the mock");
    assert!(
        first_rel_idx < acq_idx,
        "concurrent acquire_dir_lease(sub2) must flush ReleaseDirLease(ROOT_INODE, d3) first"
    );
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(mount_a.dir_lease(sub2.inode), Some(d4));
    assert_eq!(srv.dir_lease_epoch(sub2.inode, job_a), Some(d4));
    assert_eq!(
        srv.dir_lease_owner(sub2.inode),
        Some(sub2.inode),
        "mock dir_lease_owner_by_inode[sub2] must not be erased by outer ReleaseDirLease(ROOT)"
    );
    assert_eq!(
        mount_b.lookup(sub2.inode, "anything"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub2.inode,
            holder_job_id: job_a,
        })
    );
    let part2_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        part2_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: sub2.inode,
            epoch: d4,
            ops_flushed: 0,
        })]
    );
}

#[test]
fn acquire_dir_lease_lost_reply_after_apply_keeps_polling_and_releases_orphan() {
    let srv = MockVolumeServer::new(321);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(321, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(321, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir = mount_a
        .mkdir(ROOT_INODE, "orphan_dir", 0o755, 0, 0)
        .unwrap();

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
    assert_eq!(mount_a.dir_lease(dir.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(srv.has_dir_lease(dir.inode, job_a));
    let orphan_epoch = srv.dir_lease_epoch(dir.inode, job_a).unwrap();

    // Contender triggers recall of the orphaned directory lease.
    assert!(matches!(
        mount_b.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));

    // ONE poll_and_handle_recalls(true) fetches the notice and releases the orphan.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir.inode,
            epoch: orphan_epoch,
            ops_flushed: 0,
        })]
    );
    assert!(!srv.has_dir_lease(dir.inode, job_a));

    // Contender's acquire now succeeds.
    assert!(mount_b.acquire_dir_lease(dir.inode).is_ok());

    // Orphan set is empty and next poll on mount_a sends no PollRecalls.
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn sync_mount_handles_deferred_dir_recall_flushes_batch_and_counts_ops() {
    let srv = MockVolumeServer::new(332);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(332, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(332, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir1 = mount_b
        .mkdir(ROOT_INODE, "sync_recall_d1", 0o755, 0, 0)
        .unwrap();
    let dir2 = mount_b
        .mkdir(ROOT_INODE, "sync_recall_d2", 0o755, 0, 0)
        .unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_a.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(dir1.inode, "batched_b.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .mkdir(dir1.inode, "batched_sub", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir1.inode), 3);

    // Mount B contends on dir1, queuing DirRecall(dir1, d1) on the service.
    assert_eq!(
        mount_b.lookup(dir1.inode, "batched_a.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir1.inode,
            holder_job_id: job_a,
        })
    );

    // Defer DirRecall(dir1, d1) behind an in-flight acquire_dir_lease(dir2) on another thread.
    let entered = SyncTestLatch::new();
    let release = SyncTestLatch::new();
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |_| {
        entered_hook.signal();
        release_hook.wait("poll thread to defer DirRecall behind acquire_dir_lease(dir2)");
    }));

    let _release_guard = SignalOnDrop(Arc::clone(&release));
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let mount_a_acq = Arc::clone(&mount_a);
    let dir2_ino = dir2.inode;
    let entered_abort = Arc::clone(&entered);
    let acq_thread = thread::spawn(move || {
        let _entered_guard = SignalOnDrop(entered_abort);
        let res = mount_a_acq.acquire_dir_lease(dir2_ino);
        let _ = res_tx.send(res);
    });

    entered.wait("acquire_dir_lease(dir2) to enter hook");
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(mount_a.debug_recall_state_counts(), (1, 0, 1, 1, 0));

    release.signal();
    let d2 = res_rx
        .recv_timeout(SYNC_RECALL_WAIT_TIMEOUT)
        .expect("timed out waiting for acquire_dir_lease(dir2)")
        .expect("acquire_dir_lease(dir2) must succeed");
    acq_thread
        .join()
        .expect("acquire_dir_lease(dir2) thread panicked");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));
    assert_eq!(mount_a.dir_lease(dir1.inode), Some(d1));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    let applied = mount_a
        .sync_mount()
        .expect("sync_mount must flush deferred DirRecall batch and release lease");
    assert_eq!(
        applied, 3,
        "sync_mount return value must count the 3 ops flushed by the deferred directory recall"
    );
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                if dir_inode == dir1.inode && epoch == d1
        )),
        "sync_mount must send ReleaseDirLease for the deferred DirRecall"
    );
    assert!(mount_a.dir_lease(dir1.inode).is_none());
    assert!(!srv.has_dir_lease(dir1.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));
    assert!(mount_b.lookup(dir1.inode, "batched_a.txt").is_ok());
    assert!(mount_b.lookup(dir1.inode, "batched_b.txt").is_ok());
    assert!(mount_b.lookup(dir1.inode, "batched_sub").is_ok());

    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
}

#[test]
fn dir_lease_truncate_only_publishes_size() {
    let sizes = [4096u64, 5000u64, 16384u64];
    let flush_modes = [
        DirFlushMode::FsyncDir,
        DirFlushMode::FsyncFile,
        DirFlushMode::SyncMount,
        DirFlushMode::DirRecall,
    ];

    for flush_mode in flush_modes {
        for close_before_flush in [true, false] {
            for target_size in sizes {
                let srv = MockVolumeServer::new(401);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(401, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(401, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let name = format!("trunc_only_{target_size}.bin");
                let created = mount_a.create(ROOT_INODE, &name, 0o644, 0, 0).unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let trunc_attr = mount_a.truncate(created.inode, target_size).unwrap();
                assert_eq!(trunc_attr.size, target_size);
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, target_size);
                let expected = vec![0u8; target_size as usize];
                assert_eq!(
                    mount_a.read(ha, 0, target_size as usize + 64).unwrap(),
                    expected
                );

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }

                let uploads_before = blobs.upload_count();
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::FsyncFile => {
                        mount_a.fsync_file(created.inode).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::DirRecall => {
                        let outcome = mount_a.handle_dir_recall(ROOT_INODE, dir_epoch).unwrap();
                        assert!(matches!(outcome, DirRecallOutcome::Released { .. }));
                    }
                }
                assert_eq!(
                    blobs.upload_count(),
                    uploads_before,
                    "truncate-only file should not upload zero data blobs ({flush_mode:?}, close={close_before_flush}, size={target_size})"
                );

                let ctx = format!(
                    "dir_lease truncate-only ({flush_mode:?}, close={close_before_flush}, size={target_size})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn dir_lease_write_then_extend_publishes_size_and_data() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            let srv = MockVolumeServer::new(402);
            let blobs = MockBlobStore::new();
            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(402, JobId::new(0, 1), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(402, JobId::new(0, 2), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
            let created = mount_a
                .create(ROOT_INODE, "w_ext.bin", 0o644, 0, 0)
                .unwrap();
            let ha = mount_a
                .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            let prefix = vec![0xABu8; 100];
            assert_eq!(mount_a.write(ha, 0, &prefix).unwrap(), 100);
            mount_a.truncate(created.inode, 10000).unwrap();

            let mut expected = vec![0u8; 10000];
            expected[..100].copy_from_slice(&prefix);
            assert_eq!(mount_a.getattr(created.inode).unwrap().size, 10000);
            assert_eq!(mount_a.read(ha, 0, 10064).unwrap(), expected);

            if close_before_flush {
                mount_a.close(ha).unwrap();
            }
            match flush_mode {
                DirFlushMode::FsyncDir => {
                    mount_a.fsync_dir(ROOT_INODE).unwrap();
                }
                DirFlushMode::SyncMount => {
                    mount_a.sync_mount().unwrap();
                }
                DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
            }

            let ctx =
                format!("dir_lease write+extend ({flush_mode:?}, close={close_before_flush})");
            verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

            if !close_before_flush {
                mount_a.close(ha).unwrap();
            }
        }
    }
}

#[test]
fn dir_lease_write_then_shrink_publishes_truncated_data() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            for target_size in [100u64, 0u64] {
                let srv = MockVolumeServer::new(403);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(403, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(403, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "w_shrink.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
                assert_eq!(mount_a.write(ha, 0, &payload).unwrap(), 10000);
                mount_a.truncate(created.inode, target_size).unwrap();

                let expected = payload[..target_size as usize].to_vec();
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, target_size);
                assert_eq!(mount_a.read(ha, 0, 10064).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease write+shrink ({flush_mode:?}, close={close_before_flush}, target={target_size})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn dir_lease_shrink_then_extend_has_no_stale_bytes() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            // Subcase A: write 10000 -> truncate 100 -> truncate 8192.
            {
                let srv = MockVolumeServer::new(404);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(404, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(404, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "shrink_ext.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let payload = vec![0xEFu8; 10000];
                assert_eq!(mount_a.write(ha, 0, &payload).unwrap(), 10000);
                mount_a.truncate(created.inode, 100).unwrap();
                mount_a.truncate(created.inode, 8192).unwrap();

                let mut expected = vec![0u8; 8192];
                expected[..100].fill(0xEF);
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, 8192);
                assert_eq!(mount_a.read(ha, 0, 8256).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease shrink(100)+extend(8192) ({flush_mode:?}, close={close_before_flush})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }

            // Subcase B: write 100 -> truncate 0 -> truncate 4096 (empties dirty_pages, then extends size-only).
            {
                let srv = MockVolumeServer::new(405);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(405, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(405, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "shrink0_ext.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                assert_eq!(mount_a.write(ha, 0, &[0xCCu8; 100]).unwrap(), 100);
                mount_a.truncate(created.inode, 0).unwrap();
                mount_a.truncate(created.inode, 4096).unwrap();

                let expected = vec![0u8; 4096];
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, 4096);
                assert_eq!(mount_a.read(ha, 0, 4160).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease shrink(0)+extend(4096) ({flush_mode:?}, close={close_before_flush})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn no_dir_lease_truncate_sequences_comparison() {
    for close_before_flush in [true, false] {
        let srv = MockVolumeServer::new(406);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(406, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(406, JobId::new(0, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        // 1. Truncate-only: 4096, 5000, 16384.
        for sz in [4096u64, 5000u64, 16384u64] {
            let f = mount_a
                .create(ROOT_INODE, &format!("plain_trunc_{sz}.bin"), 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.truncate(f.inode, sz).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &vec![0u8; sz as usize],
                &format!("no-dir-lease truncate-only {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 2. Write 100 then extend to 10000.
        {
            let f = mount_a
                .create(ROOT_INODE, "plain_w_ext.bin", 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &[0xABu8; 100]).unwrap();
            mount_a.truncate(f.inode, 10000).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            let mut expected = vec![0u8; 10000];
            expected[..100].fill(0xAB);
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &expected,
                &format!("no-dir-lease write+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 3. Write 10000 then shrink to 100, and separately to 0.
        for sz in [100u64, 0u64] {
            let f = mount_a
                .create(ROOT_INODE, &format!("plain_w_shrink_{sz}.bin"), 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
            mount_a.write(h, 0, &payload).unwrap();
            mount_a.truncate(f.inode, sz).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &payload[..sz as usize],
                &format!("no-dir-lease write+shrink {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 4. Write 10000 -> truncate 100 -> truncate 8192 (both before publish and after publish).
        for intermediate_fsync in [false, true] {
            let f = mount_a
                .create(
                    ROOT_INODE,
                    &format!("plain_shrink_ext_{intermediate_fsync}.bin"),
                    0o644,
                    0,
                    0,
                )
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &vec![0xEFu8; 10000]).unwrap();
            if intermediate_fsync {
                mount_a.fsync_file(f.inode).unwrap();
            }
            mount_a.truncate(f.inode, 100).unwrap();
            mount_a.truncate(f.inode, 8192).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            let mut expected = vec![0u8; 8192];
            expected[..100].fill(0xEF);
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &expected,
                &format!(
                    "no-dir-lease shrink+extend (fsync={intermediate_fsync}, close={close_before_flush})"
                ),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 5. Write 100 -> truncate 0 -> truncate 4096.
        {
            let f = mount_a
                .create(ROOT_INODE, "plain_shrink0_ext.bin", 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &[0xCCu8; 100]).unwrap();
            mount_a.truncate(f.inode, 0).unwrap();
            mount_a.truncate(f.inode, 4096).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &vec![0u8; 4096],
                &format!("no-dir-lease shrink0+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }
    }
}

#[test]
fn dir_lease_size_only_sync_mount_unlinked_and_revoked() {
    // 1. Unlinked size-only file under dir lease is skipped cleanly by sync_mount.
    {
        let srv = MockVolumeServer::new(407);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(407, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount
            .create(ROOT_INODE, "ephemeral_trunc.bin", 0o644, 0, 0)
            .unwrap();
        mount.truncate(f.inode, 4096).unwrap();
        mount
            .unlink(ROOT_INODE, "ephemeral_trunc.bin", false)
            .unwrap();

        // Both CreateFile and Unlink are applied, and the unlinked size-only inode is not treated
        // as an unpublished dirty inode.
        assert_eq!(mount.sync_mount().unwrap(), 2);
    }

    // 2. Revoked dir lease with a size-only file: sync_mount must fail and count it as an
    //    unpublished dirty inode (and report the discarded dir batch op).
    {
        let srv = MockVolumeServer::new(408);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(408, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount
            .create(ROOT_INODE, "revoked_trunc.bin", 0o644, 0, 0)
            .unwrap();
        mount.truncate(f.inode, 4096).unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);

        let err = mount
            .sync_mount()
            .expect_err("sync_mount must fail when a size-only dir-lease file is lost");
        let msg = err.to_string();
        assert!(
            msg.contains("1 dirty inode(s) still unpublished")
                && msg.contains("1 batched dir op(s) discarded"),
            "expected sync_mount error to report 1 dirty inode and 1 discarded dir op, got: {msg}"
        );
    }
}

#[test]
fn finding4_concurrent_truncate_and_write_during_dir_batch_flush() {
    for fail_first_batch in [false, true] {
        for initial_has_data in [true, false] {
            for op in [
                ConcurrentBatchOp::Truncate(100),
                ConcurrentBatchOp::Truncate(0),
                ConcurrentBatchOp::Truncate(10000),
                ConcurrentBatchOp::ExtendingWrite,
            ] {
                let srv = MockVolumeServer::new(418);
                let blobs = MockBlobStore::new();
                let transport_a = FaultHookTransport::new(Arc::clone(&srv));
                let mount_a = Arc::new(
                    SharedVolumeMount::mount(
                        MountConfig::new(418, JobId::new(1, 1), PlacementEpoch(1))
                            .with_max_reconnect_retries(0),
                        Arc::clone(&transport_a),
                        Arc::clone(&blobs),
                        Arc::clone(&blobs),
                    )
                    .unwrap(),
                );
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(418, JobId::new(1, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let f = mount_a
                    .create(ROOT_INODE, "race4.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
                if initial_has_data {
                    mount_a.write(ha, 0, &[0xAAu8; 4096]).unwrap();
                } else {
                    mount_a.truncate(f.inode, 4096).unwrap();
                }

                let flush_entered = SyncTestLatch::new();
                let release_flush = SyncTestLatch::new();
                let _release_guard = SignalOnDrop(Arc::clone(&release_flush));
                {
                    let mut st = transport_a.state.lock().unwrap();
                    let entered = Arc::clone(&flush_entered);
                    let release = Arc::clone(&release_flush);
                    st.on_before_publish_dir_batch = Some(Box::new(move || {
                        entered.signal();
                        release.wait("release PublishDirBatch in finding4");
                    }));
                    if fail_first_batch {
                        st.publish_dir_batch_faults.push_back((
                            FaultMode::BeforeApply,
                            VolumeClientError::Disconnected("transient batch failure".into()),
                        ));
                    }
                }

                // Thread 1 flushes ROOT_INODE and pauses inside PublishDirBatch (after snapshotting 4096).
                let m1 = Arc::clone(&mount_a);
                let t1 = thread::spawn(move || m1.flush_dir_batch(ROOT_INODE));
                flush_entered.wait("Thread 1 to enter PublishDirBatch in finding4");

                // Thread 2 runs the concurrent truncate or extending write while flush is in flight.
                let t2_started = SyncTestLatch::new();
                let m2 = Arc::clone(&mount_a);
                let t2_started_c = Arc::clone(&t2_started);
                let t2 = thread::spawn(move || -> Result<(), VolumeClientError> {
                    t2_started_c.signal();
                    match op {
                        ConcurrentBatchOp::Truncate(sz) => {
                            let _ = m2.truncate(f.inode, sz)?;
                            Ok(())
                        }
                        ConcurrentBatchOp::ExtendingWrite => {
                            // Overlap tail of page 0 and extend into pages 1..2 ([3000..9096)).
                            let n = m2.write(ha, 3000, &[0xBBu8; 6096])?;
                            assert_eq!(n, 6096);
                            Ok(())
                        }
                    }
                });
                t2_started.wait("Thread 2 to start concurrent op in finding4");
                thread::sleep(Duration::from_millis(15));

                release_flush.signal();
                let t1_res = t1.join().unwrap();
                if fail_first_batch {
                    assert!(
                        t1_res.is_err(),
                        "expected first PublishDirBatch to fail transiently"
                    );
                } else {
                    t1_res.unwrap();
                }
                t2.join().unwrap().unwrap();

                // Sync any remaining unpublished state (required after failed batch or extending write).
                mount_a.sync_mount().unwrap();

                let expected: Vec<u8> = match op {
                    ConcurrentBatchOp::Truncate(sz) => {
                        let mut v = vec![0u8; sz as usize];
                        if initial_has_data {
                            let fill = (sz as usize).min(4096);
                            v[..fill].fill(0xAA);
                        }
                        v
                    }
                    ConcurrentBatchOp::ExtendingWrite => {
                        let mut v = vec![0u8; 9096];
                        if initial_has_data {
                            v[..3000].fill(0xAA);
                        }
                        v[3000..9096].fill(0xBB);
                        v
                    }
                };

                let ctx = format!(
                    "finding4 (fail={fail_first_batch}, data={initial_has_data}, op={op:?})"
                );
                assert_eq!(
                    mount_a.getattr(f.inode).unwrap().size,
                    expected.len() as u64,
                    "{ctx}: mount_a getattr wrong size"
                );
                assert_eq!(
                    mount_a.read(ha, 0, expected.len() + 64).unwrap(),
                    expected,
                    "{ctx}: mount_a read wrong bytes"
                );
                verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
                mount_a.close(ha).unwrap();
            }
        }
    }
}

#[test]
fn dir_lease_failed_batch_retry_after_truncate_zero_and_unlink() {
    // 1. Failed batch flush -> truncate(0) -> retry: publishes size=0, extents=[], and updated mtime.
    {
        let srv = MockVolumeServer::new(420);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(420, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(420, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_zero.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xEEu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        // Sleep 2ms so truncate's mtime is strictly newer than the write's mtime.
        thread::sleep(Duration::from_millis(2));
        let trunc_attr = mount_a.truncate(f.inode, 0).unwrap();
        assert_eq!(trunc_attr.size, 0);
        mount_a.close(ha).unwrap();

        let uploads_before_retry = blobs.upload_count();
        mount_a.sync_mount().unwrap();
        assert_eq!(
            blobs.upload_count(),
            uploads_before_retry,
            "retry after truncate(0) should not upload any blobs"
        );
        assert!(!mount_a.has_unpublished_state(f.inode));

        // Inspect the committed CreateFile op in the server RPC log.
        let last_batch_create = srv
            .rpc_log()
            .into_iter()
            .rev()
            .find_map(|r| match r.request {
                VolumeRequest::PublishDirBatch { ops, .. } => ops.into_iter().find_map(|op| {
                    if let DirBatchOp::CreateFile {
                        inode,
                        extents,
                        size,
                        mtime_unix_ms,
                        ..
                    } = op
                        && inode == f.inode
                    {
                        Some((extents, size, mtime_unix_ms))
                    } else {
                        None
                    }
                }),
                _ => None,
            })
            .expect("must have committed PublishDirBatch with CreateFile");
        assert!(last_batch_create.0.is_empty(), "extents must be cleared");
        assert_eq!(last_batch_create.1, 0, "size must be 0");
        assert_eq!(
            last_batch_create.2, trunc_attr.mtime_unix_ms,
            "truncate mtime must be propagated in CreateFile"
        );

        verify_second_mount_file(&mount_b, f.inode, &[], "retry after truncate(0)");
    }

    // 2. Failed batch flush -> truncate(0) -> unlink -> close -> retry: CreateFile carries
    //    size=0 and empty extents (not prior attempt's 5000 bytes), Unlink removes it cleanly.
    {
        let srv = MockVolumeServer::new(421);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(421, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(421, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_zero_unlink.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xDDu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        mount_a.truncate(f.inode, 0).unwrap();
        mount_a
            .unlink(ROOT_INODE, "retry_zero_unlink.bin", false)
            .unwrap();
        mount_a.close(ha).unwrap();

        assert_eq!(mount_a.sync_mount().unwrap(), 2);
        assert!(!mount_a.has_unpublished_state(f.inode));

        let last_batch_create = srv
            .rpc_log()
            .into_iter()
            .rev()
            .find_map(|r| match r.request {
                VolumeRequest::PublishDirBatch { ops, .. } => ops.into_iter().find_map(|op| {
                    if let DirBatchOp::CreateFile {
                        inode,
                        extents,
                        size,
                        ..
                    } = op
                        && inode == f.inode
                    {
                        Some((extents, size))
                    } else {
                        None
                    }
                }),
                _ => None,
            })
            .expect("must have committed PublishDirBatch with CreateFile");
        assert!(
            last_batch_create.0.is_empty(),
            "unlinked file retry must clear prior attempt's extents"
        );
        assert_eq!(
            last_batch_create.1, 0,
            "unlinked file retry must clear prior attempt's size"
        );
        mount_a.flush_all_and_release_idle().unwrap();
        assert!(matches!(
            mount_b.lookup(ROOT_INODE, "retry_zero_unlink.bin"),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount_b.getattr(f.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }

    // 3. Failed batch flush -> unlink (without truncate) -> close -> retry: CreateFile + Unlink
    //    commits cleanly and leaves the file removed at the service and clean on mount A.
    {
        let srv = MockVolumeServer::new(422);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(422, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(422, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_unlink_only.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xEEu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        mount_a
            .unlink(ROOT_INODE, "retry_unlink_only.bin", false)
            .unwrap();
        mount_a.close(ha).unwrap();

        assert_eq!(mount_a.sync_mount().unwrap(), 2);
        assert!(!mount_a.has_unpublished_state(f.inode));
        mount_a.flush_all_and_release_idle().unwrap();
        assert!(matches!(
            mount_b.lookup(ROOT_INODE, "retry_unlink_only.bin"),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount_b.getattr(f.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }
}

#[test]
fn review2_unlinked_open_size_only_dir_lease_file_fsync_before_flush() {
    // Mount `fsync_file` (and `fsync`) on an open, locally unlinked size-only file under an
    // intact directory lease must succeed (as on `main`), then batch flush commits CreateFile
    // (size=4096) + Unlink and close succeeds.
    let srv = MockVolumeServer::new(450);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(450, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(450, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "unlinked_fsync.bin", 0o644, 0, 0)
        .unwrap();
    let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.truncate(f.inode, 4096).unwrap();
    mount_a
        .unlink(ROOT_INODE, "unlinked_fsync.bin", false)
        .unwrap();

    mount_a
        .fsync_file(f.inode)
        .expect("fsync_file on open unlinked size-only dir-lease file must succeed");
    mount_a
        .fsync(ha)
        .expect("fsync on open unlinked size-only dir-lease file must succeed");
    assert!(
        mount_a.has_unpublished_state(f.inode),
        "unpublished_size marker must stay intact until the batch commits"
    );

    assert_eq!(mount_a.sync_mount().unwrap(), 2);
    assert!(!mount_a.has_unpublished_state(f.inode));

    let committed_ops = srv
        .rpc_log()
        .into_iter()
        .rev()
        .find_map(|r| match r.request {
            VolumeRequest::PublishDirBatch { ops, .. } => Some(ops),
            _ => None,
        })
        .expect("must have committed PublishDirBatch");
    assert!(committed_ops.iter().any(|op| matches!(
        op,
        DirBatchOp::CreateFile { inode, size, extents, .. }
            if *inode == f.inode && *size == 4096 && extents.is_empty()
    )));
    assert!(committed_ops.iter().any(|op| matches!(
        op,
        DirBatchOp::Unlink { parent, name, is_dir: false }
            if *parent == ROOT_INODE && name == "unlinked_fsync.bin"
    )));

    mount_a.close(ha).unwrap();
    mount_a.flush_all_and_release_idle().unwrap();
    assert!(matches!(
        mount_b.lookup(ROOT_INODE, "unlinked_fsync.bin"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_b.getattr(f.inode),
        Err(VolumeClientError::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// Issue #1710: stop path (sync_mount + release_idle_leases), unlinked inodes,
// recalls, version conflicts, and unreachable service
// ---------------------------------------------------------------------------

#[test]
fn stop_unlinked_dirty_no_handle_after_failed_publish_and_dir_lease_local_unlink() {
    // (a) Published file: write dirty pages, fail Publish on close, guest unlinks file
    //     (no handle open), then stop (`flush_all_and_release_idle`).
    {
        let srv = MockVolumeServer::new(460);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(460, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "failed_then_unlinked.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"dirty-before-failed-publish").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount_a.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        // Guest unlinks the file after the failed close (no handle open).
        mount_a
            .unlink(ROOT_INODE, "failed_then_unlinked.bin", false)
            .unwrap();
        mount_a.mark_inode_unlinked(f.inode);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (a) must succeed for unlinked dirty inode with no handle");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(
            !sent_publish,
            "stop path (a) must send no Publish RPC for unlinked inode"
        );
        assert_eq!(
            mount_a.dirty_bytes(f.inode),
            0,
            "stop path (a) must drop dirty pages of unreferenced unlinked inode"
        );
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }

    // (b1) Never-published file created under an active directory lease, written, closed,
    //      unlinked locally (dir lease intact), then stop.
    {
        let srv = MockVolumeServer::new(461);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(461, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "local_unlinked_intact.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"never-published-intact").unwrap();
        mount_a.close(h).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_intact.bin", false)
            .unwrap();

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (b1) must succeed for locally unlinked dir-lease inode");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(
            !sent_publish,
            "stop path (b1) must send no Publish RPC for unlinked inode"
        );
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }

    // (b2) Never-published files (one with dirty pages, one size-only truncated) created under
    //      a directory lease, closed, unlinked locally, then directory lease is lost/revoked
    //      before stop (`flush_all_and_release_idle`).
    {
        let srv = MockVolumeServer::new(462);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(462, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f_dirty = mount_a
            .create(ROOT_INODE, "local_unlinked_dirty_lost.bin", 0o644, 0, 0)
            .unwrap();
        let h1 = mount_a
            .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h1, 0, b"never-published-revoked").unwrap();
        mount_a.close(h1).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_dirty_lost.bin", false)
            .unwrap();

        let f_size = mount_a
            .create(ROOT_INODE, "local_unlinked_size_lost.bin", 0o644, 0, 0)
            .unwrap();
        let h2 = mount_a
            .open(f_size.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.truncate(f_size.inode, 4096).unwrap();
        mount_a.close(h2).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_size_lost.bin", false)
            .unwrap();

        // Directory lease is revoked before stop.
        srv.force_revoke_dir_lease(ROOT_INODE);
        let _ = mount_a.flush_dir_batch(ROOT_INODE);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (b2) must succeed for locally unlinked files after dir lease loss");

        let sent_publish = srv.rpc_log()[log_start..].iter().any(|r| {
            matches!(
                r.request,
                VolumeRequest::Publish { inode, .. }
                    if inode == f_dirty.inode || inode == f_size.inode
            )
        });
        assert!(
            !sent_publish,
            "stop path (b2) must send no Publish RPC for unlinked inodes"
        );
        assert_eq!(mount_a.dirty_bytes(f_dirty.inode), 0);
        assert!(!mount_a.has_unpublished_state(f_dirty.inode));
        assert!(!mount_a.has_unpublished_state(f_size.inode));
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }
}

#[test]
fn stop_unlinked_dirty_with_open_handle_does_not_publish_or_lose_handle() {
    // (a) Published file with dirty pages, unlinked while handle stays open.
    {
        let srv = MockVolumeServer::new(463);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(463, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "open_unlinked_pub.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"still-open-unlinked").unwrap();
        mount_a
            .unlink(ROOT_INODE, "open_unlinked_pub.bin", false)
            .unwrap();
        mount_a.mark_inode_unlinked(f.inode);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("flush_all_and_release_idle must not fail on open unlinked dirty file");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(!sent_publish, "must send no Publish for open unlinked file");

        let snap = mount_a.export_mount_state();
        assert!(
            snap.open_handles
                .iter()
                .any(|oh| oh.handle == h && oh.inode == f.inode),
            "must not lose track of open handle: {snap:?}"
        );
        assert!(
            snap.dirty_inodes.is_empty(),
            "unlinked inode must not appear in dirty_inodes: {snap:?}"
        );
        assert!(
            mount_a.file_lease(f.inode).is_some(),
            "write lease must stay held while write handle is open"
        );
        assert_eq!(
            mount_a.read(h, 0, 64).unwrap(),
            b"still-open-unlinked",
            "dirty pages must remain readable while handle is still open"
        );

        // Closing the last handle drops the dirty pages, sends no Publish, and releases the lease.
        let close_log_start = srv.rpc_log().len();
        mount_a.close(h).unwrap();
        assert!(
            !srv.rpc_log()[close_log_start..].iter().any(|r| {
                matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode)
            }),
            "close of unlinked file must send no Publish"
        );
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        assert!(mount_a.file_lease(f.inode).is_none());
        let after_close = mount_a.export_mount_state();
        assert!(after_close.open_handles.is_empty(), "{after_close:?}");
        assert!(after_close.dirty_inodes.is_empty(), "{after_close:?}");
        assert!(after_close.held_file_leases.is_empty(), "{after_close:?}");
    }

    // (b) Never-published dir-lease file with dirty pages, unlinked locally while handle stays open
    //     and dir lease is revoked before stop.
    {
        let srv = MockVolumeServer::new(464);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(464, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "open_unlinked_dir.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"dir-open-unlinked").unwrap();
        mount_a
            .unlink(ROOT_INODE, "open_unlinked_dir.bin", false)
            .unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);
        let _ = mount_a.flush_dir_batch(ROOT_INODE);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("flush_all_and_release_idle must succeed on open unlinked dir-lease file");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(!sent_publish, "must send no Publish for open unlinked file");

        let snap = mount_a.export_mount_state();
        assert!(
            snap.open_handles
                .iter()
                .any(|oh| oh.handle == h && oh.inode == f.inode),
            "must not lose track of open handle: {snap:?}"
        );
        assert!(
            snap.dirty_inodes.is_empty(),
            "unlinked inode must not appear in dirty_inodes: {snap:?}"
        );
        assert_eq!(mount_a.read(h, 0, 64).unwrap(), b"dir-open-unlinked");

        mount_a.close(h).unwrap();
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        let after_close = mount_a.export_mount_state();
        assert!(after_close.open_handles.is_empty(), "{after_close:?}");
        assert!(after_close.dirty_inodes.is_empty(), "{after_close:?}");
    }
}

#[test]
fn unlink_on_one_mount_leaves_other_mount_open_handle_unaffected() {
    let srv = MockVolumeServer::new(468);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(468, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(468, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_b
        .create(ROOT_INODE, "shared_open.bin", 0o644, 0, 0)
        .unwrap();
    let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.write(hb, 0, b"mount-b-still-open").unwrap();

    // Mount A unlinks the name and runs stop cleanup on its own cache.
    mount_a
        .unlink(ROOT_INODE, "shared_open.bin", false)
        .unwrap();
    mount_a.mark_inode_unlinked(f.inode);
    mount_a.flush_all_and_release_idle().unwrap();

    // Mount B's own cache, open handle, dirty pages, and lease are completely unaffected.
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"mount-b-still-open");
    assert!(mount_b.file_lease(f.inode).is_some());
    assert!(mount_b.dirty_bytes(f.inode) > 0);
    // Cleanly close Mount B's handle (Note: MockVolumeServer removes inode on Unlink; what matters
    // is that Mount A's cache cleanup never disturbed Mount B's open handle or dirty overlay).
    let _ = mount_b.close(hb);
}

#[test]
fn recall_splits_file_only_suffix_after_publishing_a_long_link() {
    let server = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let config = MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
        DirLeaseConfig {
            max_batch_age: Duration::from_secs(3600),
            ..DirLeaseConfig::default()
        },
    );
    let mount = SharedVolumeMount::mount(config, server.clone(), blobs.clone(), blobs).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "link", &vec![1; 4095], 0o777, 0, 0)
        .unwrap();
    let data = vec![3; 1200 * 4096];
    for name in ["a", "b", "c"] {
        let ino = mount.create(ROOT_INODE, name, 0o644, 0, 0).unwrap().inode;
        let h = mount.open(ino, OpenFlags::WRITE_ONLY).unwrap();
        mount.write(h, 0, &data).unwrap();
    }
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    let mut counts = Vec::new();
    for envelope in server.rpc_log() {
        if let VolumeRequest::PublishDirBatch { ops, .. } = &envelope.request {
            counts.push(ops.len());
            let size = rvisor_warden_volume::VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: envelope._session_id,
                seq: envelope.seq,
                request: envelope.request,
            })
            .encode_frame(1)
            .unwrap()
            .len();
            assert!(size <= 120 * 1024, "relay frame has {size} bytes");
        }
    }
    assert_eq!(counts.iter().sum::<usize>(), 4);
}

#[test]
fn oversized_single_file_batch_preserves_pending_data_without_sending_a_frame() {
    let server = MockVolumeServer::new(1);
    // Small enough that even a 0-extent `CreateFile` with a 40-byte name (151 bytes) cannot fit.
    server.set_max_frame_len(128);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        server.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let name = "oversized_filename_exceeding_frame_limit";
    let ino = mount.create(ROOT_INODE, name, 0o644, 0, 0).unwrap().inode;
    let h = mount.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    mount.write(h, 0, &[5; 4096]).unwrap();
    assert!(matches!(
        mount.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Wire(
            rvisor_protocol::WireError::FrameTooLarge { .. }
        ))
    ));
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);
    assert!(server.lookup_child(ROOT_INODE, name).is_none());
    assert!(
        server
            .rpc_log()
            .iter()
            .all(|call| !matches!(call.request, VolumeRequest::PublishDirBatch { .. }))
    );
    server.set_max_frame_len(rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN);
    assert_eq!(mount.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount.close(h).unwrap();
    let reader = mount.open(ino, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount.read(reader, 0, 4096).unwrap(), vec![5; 4096]);
    mount.close(reader).unwrap();
}

#[test]
fn oversized_directory_operation_is_reported_as_discarded_on_recall_exhaustion() {
    let server = MockVolumeServer::new(1);
    // Fits `symlink("first", b"s")` (109 bytes) and `symlink("last", b"s")`, while rejecting
    // even a 0-extent `CreateFile` with a 33-byte name (144 bytes).
    server.set_max_frame_len(140);
    let blobs = MockBlobStore::new();
    let job = JobId::new(0, 1);
    let config = MountConfig::new(1, job, PlacementEpoch(1))
        .with_recall_retry_limit(2)
        .with_dir_lease_config(DirLeaseConfig {
            max_batch_age: Duration::from_secs(3600),
            ..DirLeaseConfig::default()
        });
    let mount = SharedVolumeMount::mount(config, server.clone(), blobs.clone(), blobs).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "first", b"s", 0o777, 0, 0)
        .unwrap();
    let large_name = "large_unsplittable_dir_entry_name";
    let file = mount.create(ROOT_INODE, large_name, 0o644, 0, 0).unwrap();
    let handle = mount.open(file.inode, OpenFlags::WRITE_ONLY).unwrap();
    mount.write(handle, 0, &[5; 4096]).unwrap();
    let last = mount
        .symlink(ROOT_INODE, "last", b"s", 0o777, 0, 0)
        .unwrap();
    server.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 1,
            dir_inode: ROOT_INODE,
            epoch,
            reason: RecallReason::DirMutation,
        },
    );
    assert!(matches!(
        mount.poll_and_handle_recalls(true),
        Err(VolumeClientError::Wire(
            rvisor_protocol::WireError::FrameTooLarge { .. }
        ))
    ));
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 2);
    assert!(mount.discarded_data_error().is_none());
    assert!(server.lookup_child(ROOT_INODE, "first").is_some());
    assert!(server.lookup_child(ROOT_INODE, large_name).is_none());
    assert!(server.lookup_child(ROOT_INODE, "last").is_none());
    assert_eq!(mount.lookup(ROOT_INODE, "last").unwrap(), last);
    assert_eq!(mount.getattr(file.inode).unwrap().size, 4096);
    assert_eq!(
        mount.poll_and_handle_recalls(true).unwrap(),
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch
        })]
    );
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 0);
    assert!(mount.dir_lease(ROOT_INODE).is_none());
    let error = mount.discarded_data_error().unwrap().to_string();
    assert!(error.contains("discarded 2 unpublished batched directory op(s)"));
    assert_eq!(
        mount.take_discarded_data_error().unwrap().to_string(),
        error
    );
    assert!(mount.take_discarded_data_error().is_none());
    for (name, inode) in [(large_name, file.inode), ("last", last.inode)] {
        assert!(server.lookup_child(ROOT_INODE, name).is_none());
        assert!(matches!(
            mount.lookup(ROOT_INODE, name),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount.getattr(inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }
    assert!(matches!(
        mount.close(handle),
        Err(VolumeClientError::NotFound(_))
    ));
}

#[test]
fn published_root_getattr_ignores_pending_children() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(1, 1), PlacementEpoch(1)),
        srv.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let before = mount.getattr(ROOT_INODE).unwrap();
    mount.mkdir(ROOT_INODE, "keep", 0o755, 0, 0).unwrap();
    mount.mkdir(ROOT_INODE, "remove", 0o755, 0, 0).unwrap();
    mount.unlink(ROOT_INODE, "remove", true).unwrap();
    let calls = srv.rpc_count();
    assert_eq!(mount.getattr(ROOT_INODE).unwrap(), before);
    assert_eq!(srv.rpc_count() - calls, 1);
}

#[test]
fn published_root_getattr_accepts_reply_overlapping_flush() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(srv.clone());
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1, JobId::new(1, 1), PlacementEpoch(1)),
            transport.clone(),
            blobs.clone(),
            blobs,
        )
        .unwrap(),
    );
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let before = mount.getattr(ROOT_INODE).unwrap();
    mount.mkdir(ROOT_INODE, "child", 0o755, 0, 0).unwrap();
    let publisher = mount.clone();
    transport.state.lock().unwrap().on_after_getattr = Some(Box::new(move || {
        assert_eq!(publisher.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    }));
    let calls = srv.rpc_count();
    let attr = mount.getattr(ROOT_INODE).unwrap();
    assert_eq!(
        srv.rpc_count() - calls,
        2,
        "one Getattr and one PublishDirBatch"
    );
    assert_eq!(attr, before);
}

#[test]
fn rename_evicts_replaced_destination_inode_and_tracked_lease() {
    // (a) Replacing a cached & leased file (with no open handles) evicts its cached attributes
    //     and untracks its file lease so `getattr(dst)` returns `NotFound` and recall polling stops.
    {
        let srv = MockVolumeServer::new(472);
        let blobs = MockBlobStore::new();
        let transport = FaultHookTransport::new(Arc::clone(&srv));
        let mount = SharedVolumeMount::mount(
            MountConfig::new(472, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dst = mount.create(ROOT_INODE, "dst.txt", 0o644, 0, 0).unwrap();
        let src = mount.create(ROOT_INODE, "src.txt", 0o644, 0, 0).unwrap();

        let h = mount.open(dst.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount.write(h, 0, b"stale-dst-data").unwrap();

        // Fail `close(h)` during `Publish` so `dst` remains cached with an active exclusive lease
        // and zero open handles.
        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount.cached_attr(dst.inode).is_some());
        assert!(mount.file_lease(dst.inode).is_some());
        assert!(mount.may_hold_any_lease());

        // Rename `src.txt` over `dst.txt`.
        let moved = mount
            .rename(ROOT_INODE, "src.txt", ROOT_INODE, "dst.txt")
            .unwrap();
        assert_eq!(moved.inode, src.inode);

        assert!(
            mount.cached_attr(dst.inode).is_none(),
            "replaced destination must be evicted from inode cache"
        );
        assert!(
            mount.file_lease(dst.inode).is_none(),
            "replaced destination lease must be cleared"
        );
        assert!(
            !mount.may_hold_any_lease(),
            "replaced destination lease must be untracked from session"
        );
        assert!(mount.export_mount_state().held_file_leases.is_empty());
        assert!(
            matches!(
                mount.getattr(dst.inode),
                Err(VolumeClientError::NotFound(_))
            ),
            "getattr on replaced destination must hit service and return NotFound"
        );

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for deleted destination lease"
        );

        // Self-rename must NOT evict `src`.
        let same = mount
            .rename(ROOT_INODE, "dst.txt", ROOT_INODE, "dst.txt")
            .unwrap();
        assert_eq!(same.inode, src.inode);
        assert!(mount.cached_attr(src.inode).is_some());
    }

    // (b) Replacing an empty directory that held its own root dir lease evicts its cached attr
    //     and untracks its directory lease.
    {
        let srv = MockVolumeServer::new(473);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(473, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dst_dir = mount.mkdir(ROOT_INODE, "dst_dir", 0o755, 0, 0).unwrap();
        let src_dir = mount.mkdir(ROOT_INODE, "src_dir", 0o755, 0, 0).unwrap();
        mount.acquire_dir_lease(dst_dir.inode).unwrap();
        assert!(mount.dir_lease(dst_dir.inode).is_some());
        assert!(mount.may_hold_any_lease());

        let moved = mount
            .rename(ROOT_INODE, "src_dir", ROOT_INODE, "dst_dir")
            .unwrap();
        assert_eq!(moved.inode, src_dir.inode);

        assert!(mount.cached_attr(dst_dir.inode).is_none());
        assert!(mount.dir_lease(dst_dir.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(mount.export_mount_state().held_dir_leases.is_empty());
        assert!(matches!(
            mount.getattr(dst_dir.inode),
            Err(VolumeClientError::NotFound(_))
        ));

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for deleted destination dir lease"
        );
    }
}

#[test]
fn unlink_evicts_unreferenced_inode_and_lease_while_preserving_open_handle() {
    // (a) Unlinking a cached & leased file with no open handles evicts its cache entry and
    //     untracks its lease so `getattr` returns `NotFound` and recall polling stops.
    {
        let srv = MockVolumeServer::new(474);
        let blobs = MockBlobStore::new();
        let transport = FaultHookTransport::new(Arc::clone(&srv));
        let mount = SharedVolumeMount::mount(
            MountConfig::new(474, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let victim = mount.create(ROOT_INODE, "victim.txt", 0o644, 0, 0).unwrap();
        let h = mount
            .open(victim.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount.write(h, 0, b"unlinked-stale").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount.cached_attr(victim.inode).is_some());
        assert!(mount.file_lease(victim.inode).is_some());
        assert!(mount.may_hold_any_lease());

        mount.unlink(ROOT_INODE, "victim.txt", false).unwrap();

        assert!(mount.cached_attr(victim.inode).is_none());
        assert!(mount.file_lease(victim.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(mount.export_mount_state().held_file_leases.is_empty());
        assert!(matches!(
            mount.getattr(victim.inode),
            Err(VolumeClientError::NotFound(_))
        ));

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for unlinked file lease"
        );
    }

    // (b) Unlinking an empty directory that held a root dir lease evicts it and untracks the lease.
    {
        let srv = MockVolumeServer::new(475);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(475, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dir = mount.mkdir(ROOT_INODE, "victim_dir", 0o755, 0, 0).unwrap();
        mount.acquire_dir_lease(dir.inode).unwrap();
        assert!(mount.dir_lease(dir.inode).is_some());

        mount.unlink(ROOT_INODE, "victim_dir", true).unwrap();

        assert!(mount.cached_attr(dir.inode).is_none());
        assert!(mount.dir_lease(dir.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(matches!(
            mount.getattr(dir.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }

    // (c) Unlinking a file that still has an open handle keeps the handle, dirty overlay, and
    //     lease intact until `close`, while suppressing `Publish` on flush/close.
    {
        let srv = MockVolumeServer::new(476);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(476, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount
            .create(ROOT_INODE, "open_victim.txt", 0o644, 0, 0)
            .unwrap();
        let h = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount.write(h, 0, b"still-open-after-unlink").unwrap();

        mount.unlink(ROOT_INODE, "open_victim.txt", false).unwrap();

        assert!(
            mount.file_lease(f.inode).is_some(),
            "lease must stay held while open handle remains"
        );
        assert_eq!(
            mount.read(h, 0, 64).unwrap(),
            b"still-open-after-unlink",
            "dirty data must remain readable on open handle after unlink"
        );

        let log_start = srv.rpc_log().len();
        mount.flush_all_and_release_idle().unwrap();
        assert!(
            !srv.rpc_log()[log_start..].iter().any(
                |r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode)
            ),
            "unlinked open inode must not publish on flush"
        );

        mount.close(h).unwrap();
        assert_eq!(mount.dirty_bytes(f.inode), 0);
        assert!(mount.file_lease(f.inode).is_none());
        assert!(!mount.may_hold_any_lease());
    }
}

#[test]
fn concurrent_mount_rename_and_unlink_evicts_only_server_deleted_inode() {
    // (a) Open write handle with dirty data on `"foo"` (ino A):
    //     mount_b renames `"foo"` -> `"bar"` and creates a new `"foo"` (ino B).
    //     mount_a renames `"src"` -> `"foo"` (replacing ino B) and then unlinks `"foo"` (deleting
    //     `"src"`). mount_a must NOT mark ino A unlinked or discard its dirty writes, and MUST
    //     evict the actually deleted inodes (ino B and `"src"`).
    {
        let srv = MockVolumeServer::new(477);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(477, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(477, JobId::new(2, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let foo_a = mount_a.create(ROOT_INODE, "foo", 0o644, 0, 0).unwrap();
        let h_a = mount_a
            .open(foo_a.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h_a, 0, b"live-data-at-bar").unwrap();

        // mount_b moves `"foo"` (foo_a) to `"bar"` and creates a brand-new `"foo"` (foo_b).
        let moved_bar = mount_b
            .rename(ROOT_INODE, "foo", ROOT_INODE, "bar")
            .unwrap();
        assert_eq!(moved_bar.inode, foo_a.inode);
        let foo_b = mount_b.create(ROOT_INODE, "foo", 0o644, 0, 0).unwrap();
        assert_ne!(foo_b.inode, foo_a.inode);

        // Cache foo_b on mount_a too so we also verify foo_b gets evicted when replaced.
        let looked_up_b = mount_a.lookup(ROOT_INODE, "foo").unwrap();
        assert_eq!(looked_up_b.inode, foo_b.inode);
        assert!(mount_a.cached_attr(foo_b.inode).is_some());

        // mount_a creates `"src"` and renames `"src"` -> `"foo"`, replacing foo_b on the service.
        let src_a = mount_a.create(ROOT_INODE, "src", 0o644, 0, 0).unwrap();
        let renamed_src = mount_a
            .rename(ROOT_INODE, "src", ROOT_INODE, "foo")
            .unwrap();
        assert_eq!(renamed_src.inode, src_a.inode);

        assert!(
            mount_a.cached_attr(foo_b.inode).is_none(),
            "replaced inode foo_b must be evicted"
        );
        assert!(matches!(
            mount_a.getattr(foo_b.inode),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(
            mount_a.file_lease(foo_a.inode).is_some(),
            "live renamed inode foo_a must keep its file lease"
        );
        assert!(
            mount_a.dirty_bytes(foo_a.inode) > 0,
            "live renamed inode foo_a must keep its dirty data"
        );

        // mount_a unlinks `"foo"` (now src_a).
        mount_a.unlink(ROOT_INODE, "foo", false).unwrap();
        assert!(
            mount_a.cached_attr(src_a.inode).is_none(),
            "unlinked inode src_a must be evicted"
        );
        assert!(matches!(
            mount_a.getattr(src_a.inode),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(
            mount_a.file_lease(foo_a.inode).is_some(),
            "live renamed inode foo_a must still hold its file lease after unlink of new foo"
        );

        // Closing h_a must publish foo_a's dirty writes, visible to mount_b at `"bar"`.
        mount_a.close(h_a).unwrap();
        let bar_attr = mount_b.lookup(ROOT_INODE, "bar").unwrap();
        assert_eq!(bar_attr.inode, foo_a.inode);
        let h_b = mount_b.open(bar_attr.inode, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(h_b, 0, 64).unwrap(),
            b"live-data-at-bar",
            "dirty writes on foo_a must be published and readable at bar"
        );
        mount_b.close(h_b).unwrap();
    }

    // (b) Cached file lease with no open handle (after a failed close) on `"foo2"` (ino A):
    //     mount_b renames `"foo2"` -> `"bar2"` and creates a new `"foo2"` (ino B).
    //     mount_a unlinks `"foo2"` (deleting ino B). mount_a must keep its live lease and dirty
    //     data for ino A so a subsequent flush publishes them to `"bar2"`.
    {
        let srv = MockVolumeServer::new(478);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(478, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(478, JobId::new(2, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let foo2_a = mount_a.create(ROOT_INODE, "foo2", 0o644, 0, 0).unwrap();
        let h_a = mount_a
            .open(foo2_a.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h_a, 0, b"deferred-flush-at-bar2").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount_a.close(h_a),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount_a.file_lease(foo2_a.inode).is_some());
        assert!(mount_a.may_hold_any_lease());

        mount_b
            .rename(ROOT_INODE, "foo2", ROOT_INODE, "bar2")
            .unwrap();
        let foo2_b = mount_b.create(ROOT_INODE, "foo2", 0o644, 0, 0).unwrap();
        assert_ne!(foo2_b.inode, foo2_a.inode);

        mount_a.unlink(ROOT_INODE, "foo2", false).unwrap();

        assert!(
            mount_a.cached_attr(foo2_a.inode).is_some(),
            "live renamed inode foo2_a must remain cached"
        );
        assert!(
            mount_a.file_lease(foo2_a.inode).is_some(),
            "live renamed inode foo2_a must keep its active lease"
        );
        assert!(
            mount_a.may_hold_any_lease(),
            "session must keep tracking foo2_a's live lease"
        );
        assert!(
            mount_a
                .export_mount_state()
                .held_file_leases
                .iter()
                .any(|l| l.inode == foo2_a.inode),
            "held_file_leases must still include foo2_a"
        );

        mount_a.flush_all_and_release_idle().unwrap();

        let bar2_attr = mount_b.lookup(ROOT_INODE, "bar2").unwrap();
        assert_eq!(bar2_attr.inode, foo2_a.inode);
        let h_b = mount_b.open(bar2_attr.inode, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(h_b, 0, 64).unwrap(),
            b"deferred-flush-at-bar2",
            "deferred dirty writes on foo2_a must be published and readable at bar2"
        );
        mount_b.close(h_b).unwrap();
    }
}

#[test]
fn contiguous_2200_page_leased_create_coalesces_to_single_extent_and_splits_on_overwrite() {
    let server = MockVolumeServer::new(10);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "contig_9m.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let mut payload = vec![0u8; 2200 * 4096];
    for (page, chunk) in payload.chunks_mut(4096).enumerate() {
        chunk.fill((page % 251) as u8);
    }
    mount_a.write(h, 0, &payload).unwrap();
    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount_a.close(h).unwrap();

    // Must have coalesced all 2,200 contiguous pages into 2 blob-cap-bounded ExtentDeltas in 1 PublishDirBatch frame.
    let batch_rpcs: Vec<_> = server
        .rpc_log()
        .into_iter()
        .filter(|r| matches!(r.request, VolumeRequest::PublishDirBatch { .. }))
        .collect();
    assert_eq!(batch_rpcs.len(), 1);
    let encoded_len = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 1,
        seq: 1,
        request: batch_rpcs[0].request.clone(),
    })
    .encode_frame(1)
    .unwrap()
    .len();
    assert!(
        encoded_len <= rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN,
        "PublishDirBatch frame {encoded_len} exceeded relay limit"
    );
    match &batch_rpcs[0].request {
        VolumeRequest::PublishDirBatch { ops, .. } => {
            assert_eq!(ops.len(), 1);
            match &ops[0] {
                DirBatchOp::CreateFile { extents, size, .. } => {
                    let blob_cap = rvisor_warden_volume::cache::MAX_EXTENT_UPLOAD_BYTES as u64;
                    assert_eq!(blob_cap, rvisor_blob::DEFAULT_BLOB_CAP as u64);
                    assert_eq!(
                        extents.len(),
                        2,
                        "2200 contiguous pages (9,011,200 B) must coalesce to 2 blob-cap-bounded extents"
                    );
                    assert_eq!(extents[0].file_offset, 0);
                    assert_eq!(extents[0].len, blob_cap);
                    assert_eq!(extents[1].file_offset, blob_cap);
                    assert_eq!(extents[1].len, (2200 * 4096) as u64 - blob_cap);
                    assert_eq!(*size, (2200 * 4096) as u64);
                }
                other => panic!("expected CreateFile, got {other:?}"),
            }
        }
        _ => unreachable!(),
    }

    // Release dir lease so mount_b can look up and read back identically.
    mount_a.release_idle_leases().unwrap();
    let attr_b = mount_b.lookup(ROOT_INODE, "contig_9m.bin").unwrap();
    assert_eq!(attr_b.size, (2200 * 4096) as u64);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb, 0, payload.len()).unwrap(), payload);
    mount_b.close(hb).unwrap();
    mount_b.release_idle_leases().unwrap();

    // Single-page mid-file overwrite must split the coalesced extent cleanly on both client and server.
    let mid_page = 1100usize;
    let mid_offset = (mid_page * 4096) as u64;
    let replacement = vec![0xEEu8; 4096];
    let hw = mount_a.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(hw, mid_offset, &replacement).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    payload[mid_page * 4096..(mid_page + 1) * 4096].copy_from_slice(&replacement);
    let hb2 = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb2, 0, payload.len()).unwrap(), payload);
    mount_b.close(hb2).unwrap();
}

#[test]
fn sparse_2200_page_leased_create_with_trailing_truncate_splits_and_publishes_within_relay_limit() {
    let server = MockVolumeServer::new(11);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_leased.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        let page = vec![(i % 251) as u8; 4096];
        mount_a.write(h, off, &page).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 16384;
    mount_a.truncate(ino, trailing_size).unwrap();

    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();

    // Every wire frame sent to the server must stay <= MAX_RELAY_FRAME_LEN.
    let mut dir_batch_count = 0usize;
    let mut publish_count = 0usize;
    let mut truncate_count = 0usize;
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
            "RPC {:?} frame length {frame_len} exceeded MAX_RELAY_FRAME_LEN",
            call.request
        );
        match call.request {
            VolumeRequest::PublishDirBatch { .. } => dir_batch_count += 1,
            VolumeRequest::Publish { .. } => publish_count += 1,
            VolumeRequest::Truncate { new_size, .. } if new_size == trailing_size => {
                truncate_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(dir_batch_count, 1);
    assert!(publish_count >= 1, "expected continuation Publish RPC(s)");
    assert_eq!(truncate_count, 1, "expected trailing Truncate RPC");

    // Verify full size and spot-check pages across prefix, continuation, sparse holes, and tail.
    mount_a.release_idle_leases().unwrap();
    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_leased.bin").unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 1, 1000, 2000, 2115, 2116, 2150, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 251) as u8; 4096],
            "mismatch at sparse page {i}"
        );
        assert_eq!(
            mount_b.read(hb, off + 4096, 4096).unwrap(),
            vec![0u8; 4096],
            "expected zero hole after sparse page {i}"
        );
    }
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 16384).unwrap(),
        vec![0u8; 16384]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn sparse_2200_page_leased_create_mid_continuation_failure_retries_with_zero_data_loss() {
    let server = MockVolumeServer::new(12);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&server));
    let failed_once = Arc::new(AtomicBool::new(false));
    let failed_once_cb = Arc::clone(&failed_once);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if matches!(req, VolumeRequest::Publish { .. })
            && !failed_once_cb.swap(true, Ordering::SeqCst)
        {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Remote {
                    code: wire_code::IO,
                    message: "injected continuation publish failure".into(),
                },
            ))
        } else {
            None
        }
    }));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_retry.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 241) as u8; 4096]).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 8192;
    mount_a.truncate(ino, trailing_size).unwrap();

    // First flush commits the empty CreateFile, then fails on the first continuation Publish.
    assert!(matches!(
        mount_a.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Remote {
            code: wire_code::IO,
            ..
        })
    ));
    assert!(failed_once.load(Ordering::SeqCst));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(
        mount_a.has_unpublished_state(ino),
        "remaining dirty pages and unpublished_size must be preserved after mid-continuation error"
    );

    // Retry via sync_mount completes remaining dirty pages + trailing truncate with zero data loss.
    mount_a.sync_mount().unwrap();
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();
    mount_a.release_idle_leases().unwrap();

    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_retry.bin").unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 1024, 2115, 2116, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 241) as u8; 4096]
        );
    }
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 8192).unwrap(),
        vec![0u8; 8192]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn dir_lease_lost_size_only_file_returns_inconsistent_state_without_rpcs() {
    let server = MockVolumeServer::new(14);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount
        .create(ROOT_INODE, "size_only_lost.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    // Extend local_size > attr.size (4096 > 0) with zero dirty pages, setting unpublished_size.
    mount.truncate(ino, 4096).unwrap();

    // Force-revoke the directory lease on the server before CreateFile ever publishes, then
    // trigger stale-epoch detection via flush_dir_batch.
    server.force_revoke_dir_lease(ROOT_INODE);
    assert!(matches!(
        mount.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::StaleLeaseEpoch { .. })
    ));

    let rpcs_before = server.rpc_log().len();
    assert!(matches!(
        mount.publish_dirty(ino),
        Err(VolumeClientError::InconsistentState(_))
    ));
    let new_rpcs = &server.rpc_log()[rpcs_before..];
    assert!(
        new_rpcs.iter().all(|c| !matches!(
            c.request,
            VolumeRequest::AcquireLease { .. } | VolumeRequest::Truncate { .. }
        )),
        "dir-lease-lost size-only inode must not send AcquireLease or Truncate RPCs: {new_rpcs:?}"
    );
}

#[test]
fn sparse_2200_page_leased_create_trailing_truncate_failure_retries_via_sync_mount() {
    let server = MockVolumeServer::new(15);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&server));
    let failed_trunc = Arc::new(AtomicBool::new(false));
    let failed_trunc_cb = Arc::clone(&failed_trunc);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if matches!(req, VolumeRequest::Truncate { .. })
            && !failed_trunc_cb.swap(true, Ordering::SeqCst)
        {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Remote {
                    code: wire_code::IO,
                    message: "injected trailing truncate failure".into(),
                },
            ))
        } else {
            None
        }
    }));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_trunc_retry.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 233) as u8; 4096]).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 12288;
    mount_a.truncate(ino, trailing_size).unwrap();

    // CreateFile + all continuation Publish chunks commit; only the final trailing Truncate fails.
    assert!(matches!(
        mount_a.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Remote {
            code: wire_code::IO,
            ..
        })
    ));
    assert!(failed_trunc.load(Ordering::SeqCst));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(
        mount_a.has_unpublished_state(ino),
        "pending trailing truncate must keep inode marked unpublished"
    );

    // Retry via sync_mount issues the trailing Truncate without re-publishing clean extents.
    let publish_count_before = server
        .rpc_log()
        .iter()
        .filter(|c| matches!(c.request, VolumeRequest::Publish { .. }))
        .count();
    mount_a.sync_mount().unwrap();
    assert!(!mount_a.has_unpublished_state(ino));
    let publish_count_after = server
        .rpc_log()
        .iter()
        .filter(|c| matches!(c.request, VolumeRequest::Publish { .. }))
        .count();
    assert_eq!(
        publish_count_after, publish_count_before,
        "retry should only send trailing Truncate, not re-publish already-clean extents"
    );
    mount_a.close(h).unwrap();
    mount_a.release_idle_leases().unwrap();

    let attr_b = mount_b
        .lookup(ROOT_INODE, "sparse_trunc_retry.bin")
        .unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 12288).unwrap(),
        vec![0u8; 12288]
    );
    assert_eq!(
        mount_b
            .read(hb, ((num_pages - 1) as u64) * 8192, 4096)
            .unwrap(),
        vec![((num_pages - 1) % 233) as u8; 4096]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn rename_dir_with_own_root_lease_preserves_dir_to_root() {
    let srv = MockVolumeServer::new(479);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(479, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let parent_a = mount.mkdir(ROOT_INODE, "parent_a", 0o755, 0, 0).unwrap();
    let child_own = mount
        .mkdir(parent_a.inode, "child_own", 0o755, 0, 0)
        .unwrap();
    let outside = mount.mkdir(ROOT_INODE, "outside", 0o755, 0, 0).unwrap();

    let ep_parent = mount.acquire_dir_lease(parent_a.inode).unwrap();
    let ep_child = mount.acquire_dir_lease(child_own.inode).unwrap();
    assert_ne!(ep_parent, ep_child);

    // Create a nested directory under `parent_a`'s lease as well.
    let nested_in_parent = mount
        .mkdir(parent_a.inode, "nested_in_parent", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount.dir_lease(nested_in_parent.inode), Some(ep_parent));

    // Move `child_own` (which holds its own root lease) out of `parent_a` into `outside`.
    mount
        .rename(parent_a.inode, "child_own", outside.inode, "child_moved")
        .unwrap();

    // `child_own`'s own root lease must still be tracked in `dir_to_root` and usable locally.
    assert_eq!(
        mount.dir_lease(child_own.inode),
        Some(ep_child),
        "moving a directory that holds its own root lease must preserve dir_to_root"
    );
    let rpcs_before = srv.rpc_count();
    let local_file = mount
        .create(child_own.inode, "under_moved.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(
        srv.rpc_count(),
        rpcs_before,
        "child_own's own dir lease must still batch local creates with zero RPCs"
    );
    assert_eq!(
        mount
            .lookup(child_own.inode, "under_moved.txt")
            .unwrap()
            .inode,
        local_file.inode
    );

    // Moving `nested_in_parent` (owned by `parent_a`) out of `parent_a` must detach it.
    mount
        .rename(
            parent_a.inode,
            "nested_in_parent",
            outside.inode,
            "nested_moved",
        )
        .unwrap();
    assert_eq!(
        mount.dir_lease(nested_in_parent.inode),
        None,
        "moving a nested directory out of its leased root must detach it from dir_to_root"
    );
}
