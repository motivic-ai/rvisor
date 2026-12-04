use crate::harness::*;

// ---------------------------------------------------------------------------
// Test 19: Exit reporting tracks unpublished / discarded data, not last close failure (#1694)
// ---------------------------------------------------------------------------

#[test]
fn close_publish_failure_repaired_later_leaves_no_exit_error() {
    let server = SharedMockVolumeServer::new(1901);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1901,
        JobId::new(19, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1901, JobId::new(19, 2));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/repaired.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"first-attempt")
        .unwrap();

    // Service goes unreachable during close: guest sees EIO.
    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest re-opens, writes final bytes, and closes cleanly.
    transport.set_unreachable(false);
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/repaired.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"final-repaired-bytes")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repaired close failure must not leave a sticky exit error"
    );
    assert!(handle.volume_fs().sync_mount().is_ok());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/repaired.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"final-repaired-bytes");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unrepaired_close_failure_publishes_on_sync_mount_once_service_returns() {
    let server = SharedMockVolumeServer::new(1902);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1902,
        JobId::new(19, 3),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1902, JobId::new(19, 4));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/unrepaired.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"unrepaired-payload")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Guest does nothing more; service returns before exit sync_mount().
    transport.set_unreachable(false);
    assert!(
        handle.take_last_error().is_none(),
        "still-dirty close failure is reported by sync_mount, not last_error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must publish remaining dirty inode once service is back");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/unrepaired.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"unrepaired-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unrepaired_close_failure_still_unreachable_at_exit_reports_and_retries_cleanly() {
    let server = SharedMockVolumeServer::new(1903);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1903,
        JobId::new(19, 5),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1903, JobId::new(19, 6));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/still_down.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"survives-failed-sync-mount")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    assert!(handle.take_last_error().is_none());

    // Service still unreachable at exit: sync_mount must fail naming what remains.
    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail when dirty inode cannot be published");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to count remaining unpublished dirty inode, got: {msg}"
    );

    // Service returns: a second sync_mount succeeds and nothing was dropped.
    transport.set_unreachable(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must succeed once service returns");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/still_down.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"survives-failed-sync-mount");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn close_idle_lease_release_failure_with_no_dirty_data_records_no_error() {
    let server = SharedMockVolumeServer::new(1904);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1904,
        JobId::new(19, 7),
        false,
    );

    // Create an initial file cleanly.
    let fd_init = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_write.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd_init, b"existing")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_init).unwrap();

    // Re-open for write, write nothing, then fail ReleaseLease at close.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_write.txt",
            OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    transport.set_unreachable(true);
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "failed idle lease release with nothing dirty must not record an exit error"
    );
    assert!(
        handle.volume_fs().sync_mount().is_ok(),
        "sync_mount with nothing dirty must succeed even while service is unreachable"
    );
}

#[test]
fn two_files_one_repaired_one_unrepaired_sync_mount_counts_one() {
    let server = SharedMockVolumeServer::new(1905);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1905,
        JobId::new(19, 8),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1905, JobId::new(19, 9));

    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_a.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd_b = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_b.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"a-initial")
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_b, b"b-unrepaired")
        .unwrap();

    // Both closes fail during a short outage.
    transport.set_unreachable(true);
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a),
        Err(Errno::EIO)
    );
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_b),
        Err(Errno::EIO)
    );

    // Service returns briefly; guest repairs only file_a.
    transport.set_unreachable(false);
    let fd_a2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_a.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a2, b"a-repaired")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a2).unwrap();

    // Service unreachable again at exit: only file_b remains unpublished (count == 1).
    transport.set_unreachable(true);
    assert!(handle.take_last_error().is_none());
    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while file_b remains unpublished");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && !msg.contains("2 dirty inode"),
        "expected sync_mount error to count exactly 1 remaining dirty inode, got: {msg}"
    );

    // Service returns: sync_mount publishes file_b, and both files have expected bytes.
    transport.set_unreachable(false);
    handle.volume_fs().sync_mount().unwrap();
    for (path, expected) in [
        (&b"/vol/file_a.txt"[..], &b"a-repaired"[..]),
        (&b"/vol/file_b.txt"[..], &b"b-unrepaired"[..]),
    ] {
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected);
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn discarded_dir_batch_on_stale_epoch_stays_recorded_after_later_publish() {
    let server = SharedMockVolumeServer::new(1906);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 10);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1906, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    // Queue 2 batched directory operations (no file dirty pages, so only the dir batch holds them).
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_dir", 0o755)
        .unwrap();
    let empty_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/lost_empty.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, empty_fd).unwrap();

    // Server revokes the dir lease and sends a recall; handle_dir_recall gets StaleLeaseEpoch
    // and discards the 2 pending ops while returning Ok(Revoked).
    server.revoke_dir_lease(ROOT_INODE);
    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
        })]
    );

    // Later successful create/write/close of another file must NOT clear the sticky loss record.
    let ok_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/later_ok.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, ok_fd, b"later-ok-bytes")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, ok_fd).unwrap();

    let err = handle
        .take_last_error()
        .expect("discarded dir batch ops must stay recorded in take_last_error()");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('2') && msg.contains("directory"),
        "expected error naming 2 discarded directory ops, got: {msg}"
    );
}

#[test]
fn discarded_dir_batch_on_reconnect_revocation_stays_recorded_after_later_publish() {
    let server = SharedMockVolumeServer::new(1907);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 11);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1907, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    // Queue 1 batched mkdir under the root dir lease.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_on_reconnect", 0o755)
        .unwrap();

    // Simulate a transient disconnect on the next non-OpenSession RPC (lookup) whose automatic
    // OpenSession reconnect reports the root dir lease as revoked.
    server.revoke_dir_lease(ROOT_INODE);
    transport.inject_fault(
        RpcTag::Other,
        VolumeClientError::Disconnected("transient relay drop".into()),
    );
    transport.set_next_open_session_revoked(vec![HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: dir_epoch,
    }]);

    // An unrelated stat triggers reconnect + apply_revoked_leases, silently dropping the batch.
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/nonexistent"),
        Err(Errno::ENOENT)
    );

    // Later successful publish of another file must NOT clear the sticky loss record.
    let ok_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/after_reconnect.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, ok_fd, b"after-reconnect-ok")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, ok_fd).unwrap();

    let err = handle
        .take_last_error()
        .expect("dir batch dropped by reconnect revocation must stay recorded");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('1') && msg.contains("directory"),
        "expected error naming 1 discarded directory op, got: {msg}"
    );
}

#[test]
fn sync_mount_flushes_non_root_dir_lease_batch() {
    let server = SharedMockVolumeServer::new(1908);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 12);
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1908, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1908, JobId::new(19, 13));

    // Create a subdirectory without a root dir lease, then acquire a dir lease on that subdir.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let sub_st = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/vol/sub").unwrap();
    let sub_ino = handle_a.resolve_vol_ino(sub_st.ino).unwrap();
    assert_ne!(sub_ino, ROOT_INODE);
    mount.acquire_dir_lease(sub_ino).unwrap();

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/sub/nested.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"non-root-dir-lease-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 0);

    // sync_mount() must flush non-root directory leases as well as ROOT_INODE.
    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(applied, 1);
    assert!(handle_a.take_last_error().is_none());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/sub/nested.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"non-root-dir-lease-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn sync_mount_with_nothing_unpublished_sends_no_publish_or_lease_acquire() {
    let server = SharedMockVolumeServer::new(1909);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1909,
        JobId::new(19, 14),
        true,
    );

    // Create, write, close a file, then flush it so nothing remains unpublished.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/clean.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"already-published")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(handle.volume_fs().sync_mount().unwrap(), 1);

    // Clear RPC log and call sync_mount() again with nothing unpublished (and with the recall
    // thread never having run, even while this mount still holds its directory lease).
    transport.take_rpcs();
    assert_eq!(handle.volume_fs().sync_mount().unwrap(), 0);

    let rpcs = transport.take_rpcs();
    assert!(
        rpcs.is_empty(),
        "sync_mount with nothing unpublished and no deferred/pushed recalls must send no RPCs (and never PollRecalls), got: {rpcs:?}"
    );
    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 20: Review fixes for #1723 (unlinked dirty inodes, transport short-circuit,
//          idle lease release on repair, dir-lease install/in-flight accounting)
// ---------------------------------------------------------------------------

#[test]
fn close_failure_repaired_by_unlink_and_recreate_clears_exit_error() {
    let server = SharedMockVolumeServer::new(2001);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2001,
        JobId::new(20, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2001, JobId::new(20, 2));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"stale-draft")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest repairs by unlinking and recreating the file.
    transport.set_unreachable(false);
    sb_a.vfs
        .unlink(&sb_a.thread, sb_a.ctx, b"/vol/out.txt")
        .unwrap();
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"fresh-after-unlink")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repair via unlink + recreate must leave no exit error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must succeed after unlink + recreate repair");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/out.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"fresh-after-unlink");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn close_failure_repaired_by_temp_file_rename_clears_exit_error() {
    let server = SharedMockVolumeServer::new(2002);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2002,
        JobId::new(20, 3),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2002, JobId::new(20, 4));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"stale-draft")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest repairs by writing a temp file and renaming over the failed one.
    transport.set_unreachable(false);
    let tmp_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt.tmp",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, tmp_fd, b"fresh-via-rename")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, tmp_fd).unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/out.txt.tmp",
            b"/vol/out.txt",
            0,
        )
        .unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repair via temp-file rename must leave no exit error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must succeed after rename-over repair");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/out.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"fresh-via-rename");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unlinked_never_published_dir_lease_file_not_counted_after_revocation() {
    let server = SharedMockVolumeServer::new(2003);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(20, 5);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2003, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/scratch.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"never-published-bytes")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 0);

    // Unlink locally under the directory lease, then revoke the directory lease.
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/scratch.txt")
        .unwrap();
    server.revoke_dir_lease(ROOT_INODE);
    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
        })]
    );

    // sync_mount() must not count the unlinked local inode as an unpublished dirty inode.
    assert_eq!(
        handle
            .volume_fs()
            .sync_mount()
            .expect("sync_mount must skip locally unlinked dir-lease inode"),
        0
    );
}

#[test]
fn open_fd_on_unlinked_dirty_file_does_not_fail_sync_mount() {
    let server = SharedMockVolumeServer::new(2004);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2004,
        JobId::new(20, 6),
        false,
    );

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/open_unlinked.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"still-readable-after-unlink")
        .unwrap();

    // Unlink while the descriptor stays open.
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/open_unlinked.txt")
        .unwrap();

    // Dirty pages must stay readable through the open descriptor.
    let mut buf = vec![0u8; 64];
    let n = sb.vfs.pread(&sb.thread, &sb.fds, fd, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"still-readable-after-unlink");

    // sync_mount() at exit must succeed despite the open unlinked dirty file.
    assert_eq!(
        handle
            .volume_fs()
            .sync_mount()
            .expect("sync_mount must not fail for an open descriptor on an unlinked dirty file"),
        0
    );
    assert!(handle.take_last_error().is_none());

    // Dirty pages remain readable through the open descriptor after sync_mount().
    let n2 = sb.vfs.pread(&sb.thread, &sb.fds, fd, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n2], b"still-readable-after-unlink");
}

#[test]
fn sync_mount_short_circuits_after_transport_failure_and_reports_all_five() {
    let server = SharedMockVolumeServer::new(2005);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2005,
        JobId::new(20, 7),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2005, JobId::new(20, 8));

    let mut fds = Vec::new();
    for i in 0..5usize {
        let path = format!("/vol/dirty_{i}.txt");
        let payload = format!("dirty-payload-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    transport.set_unreachable(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }

    transport.take_rpcs();
    transport.take_published_inodes();

    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while service is unreachable");
    let msg = err.to_string();
    assert!(
        msg.contains("5 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to report all 5 dirty inodes, got: {msg}"
    );

    let attempted_inodes = transport.take_published_inodes();
    let distinct: std::collections::BTreeSet<InodeId> = attempted_inodes.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        1,
        "sync_mount must stop after the first transport-wide failure and make zero publish attempts for the other four inodes, attempted: {attempted_inodes:?}"
    );

    // Once the service returns, a second sync_mount publishes all five inodes.
    transport.set_unreachable(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must publish all five inodes once service returns");
    assert!(handle.take_last_error().is_none());

    for i in 0..5usize {
        let path = format!("/vol/dirty_{i}.txt");
        let expected = format!("dirty-payload-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_short_circuits_after_blob_io_failure_and_reports_all_five() {
    let server = SharedMockVolumeServer::new(2012);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2012,
        JobId::new(20, 16),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2012, JobId::new(20, 17));

    let mut fds = Vec::new();
    for i in 0..5usize {
        let path = format!("/vol/blob_dirty_{i}.txt");
        let payload = format!("blob-dirty-payload-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    blobs.set_fail_uploads(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }

    blobs.take_upload_attempts();
    transport.take_published_inodes();

    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while blob uploader returns BlobIo");
    assert!(
        matches!(err, VolumeClientError::BlobIo(_)),
        "expected BlobIo error, got: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("5 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to report all 5 dirty inodes, got: {msg}"
    );

    let upload_attempts = blobs.take_upload_attempts();
    assert_eq!(
        upload_attempts, 1,
        "sync_mount must stop after the first BlobIo failure and make only one upload attempt, got: {upload_attempts}"
    );
    let published = transport.take_published_inodes();
    assert!(
        published.is_empty(),
        "failed blob upload must not issue Publish RPCs, got: {published:?}"
    );

    // Once the blob uploader recovers, a second sync_mount publishes all five inodes.
    blobs.set_fail_uploads(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must publish all five inodes once uploader recovers");
    assert!(handle.take_last_error().is_none());

    for i in 0..5usize {
        let path = format!("/vol/blob_dirty_{i}.txt");
        let expected = format!("blob-dirty-payload-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_continues_past_per_inode_version_conflict() {
    let server = SharedMockVolumeServer::new(2006);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2006, JobId::new(20, 9), PlacementEpoch(1))
                .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2006, JobId::new(20, 10));

    let mut fds = Vec::new();
    for i in 0..3usize {
        let path = format!("/vol/c{i}.txt");
        let payload = format!("conflict-test-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    let c0_st = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/vol/c0.txt")
        .unwrap();
    let c0_vol_ino = handle_a.resolve_vol_ino(c0_st.ino).unwrap();

    transport.set_unreachable(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }
    transport.set_unreachable(false);

    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::Publish { inode, .. } = *req
            && inode == c0_vol_ino
        {
            return Some(Err(VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 0,
                actual: 1,
            }));
        }
        None
    })));

    let err = handle_a
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail for the conflicting inode");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && !msg.contains("3 dirty inode"),
        "expected sync_mount to report 1 remaining dirty inode after publishing the other two, got: {msg}"
    );

    // The other two inodes must have published cleanly despite the conflict on c0.
    for i in 1..3usize {
        let path = format!("/vol/c{i}.txt");
        let expected = format!("conflict-test-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_releases_idle_lease_after_repairing_failed_close() {
    let server = SharedMockVolumeServer::new(2007);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2007, JobId::new(20, 11), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport_a)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg_a = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount_a),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_a,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2007, JobId::new(20, 12));

    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/lease_release.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let st = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/vol/lease_release.txt")
        .unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"repaired-by-sync-mount")
        .unwrap();

    transport_a.set_unreachable(true);
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a),
        Err(Errno::EIO)
    );
    assert!(
        mount_a.file_lease(vol_ino).is_some(),
        "failed close leaves exclusive file lease held locally"
    );

    transport_a.set_unreachable(false);
    transport_a.take_rpcs();
    handle_a
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must publish dirty inode after outage");

    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::ReleaseLease),
        "sync_mount must send ReleaseLease after publishing an idle repaired inode, got: {rpcs:?}"
    );
    assert!(
        mount_a.file_lease(vol_ino).is_none(),
        "mount must hold no file lease after sync_mount repairs an idle inode"
    );

    // Second mount can open the file for write at once without LeasePendingRecall (EAGAIN).
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/lease_release.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .expect("second mount must open repaired file for write immediately");
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"written-by-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();
}

#[test]
fn dir_lease_install_same_epoch_preserves_pending_batch() {
    // Two concurrent acquires answered with the SAME epoch, with a create buffered between the
    // two installs -> create remains in the batch and reaches the service.
    let server = SharedMockVolumeServer::new(2008);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2008, JobId::new(20, 13), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2008, JobId::new(20, 14));

    let both_entered = BoundedBarrier::new(2);
    let call_idx = Arc::new(AtomicUsize::new(0));
    let first_grant = BoundedSlot::<(DirLeaseEpoch, InodeId, u32)>::new();
    let release_second = BoundedLatch::new();
    let mut release_guard = ReleaseOnDrop::new({
        let b = Arc::clone(&both_entered);
        let g = Arc::clone(&first_grant);
        let r = Arc::clone(&release_second);
        move || {
            r.signal();
            g.abort();
            b.abort();
        }
    });

    let server_hook = Arc::clone(&server);
    let barrier_hook = Arc::clone(&both_entered);
    let idx_hook = Arc::clone(&call_idx);
    let grant_hook = Arc::clone(&first_grant);
    let release_hook = Arc::clone(&release_second);
    let session_id = mount.session_info().session_id;
    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } = *req
        {
            let my_idx = idx_hook.fetch_add(1, Ordering::AcqRel);
            barrier_hook.wait("both concurrent AcquireDirLease RPCs to enter transport hook");
            if my_idx == 0 {
                let resp = server_hook
                    .handle(VolumeRequestEnvelope {
                        session_id,
                        seq: 9999,
                        request: VolumeRequest::AcquireDirLease {
                            dir_inode,
                            reserved_ino_count,
                        },
                    })
                    .unwrap();
                if let VolumeResponse::DirLeaseGranted {
                    epoch,
                    ino_start,
                    ino_count,
                    ..
                } = resp
                {
                    grant_hook.set((epoch, ino_start, ino_count));
                    return Some(Ok(VolumeResponse::DirLeaseGranted {
                        ownership: Default::default(),
                        epoch,
                        ino_start,
                        ino_count,
                    }));
                }
                unreachable!();
            } else {
                let (epoch, ino_start, ino_count) =
                    grant_hook.wait("first AcquireDirLease grant from server");
                release_hook.wait("main thread to release second AcquireDirLease response");
                return Some(Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count,
                }));
            }
        }
        None
    })));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let m1 = Arc::clone(&mount);
    let tx1 = done_tx.clone();
    let b1 = Arc::clone(&both_entered);
    let g1 = Arc::clone(&first_grant);
    let r1 = Arc::clone(&release_second);
    let t1 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r1.signal();
            g1.abort();
            b1.abort();
        });
        let res = m1.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx1.send(res.clone());
        res
    });
    let m2 = Arc::clone(&mount);
    let tx2 = done_tx;
    let b2 = Arc::clone(&both_entered);
    let g2 = Arc::clone(&first_grant);
    let r2 = Arc::clone(&release_second);
    let t2 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r2.signal();
            g2.abort();
            b2.abort();
        });
        let res = m2.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx2.send(res.clone());
        res
    });

    // Wait for whichever thread won the first acquire to finish installing the lease.
    let epoch_1 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for first acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("first acquire_dir_lease failed: {e}"));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(epoch_1));

    // Buffer a create + write under that dir lease BEFORE the second install arrives.
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/buffered_between_installs.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"must-not-be-dropped")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // Release the second acquire (answered with the SAME epoch).
    release_guard.fire();
    let epoch_2 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for second acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("second acquire_dir_lease failed: {e}"));
    assert_eq!(t1.join().unwrap().unwrap(), epoch_1);
    assert_eq!(t2.join().unwrap().unwrap(), epoch_1);
    assert_eq!(epoch_2, epoch_1);
    transport.set_hook(None);

    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(
        applied, 1,
        "same-epoch install_lease must preserve the buffered create in the batch"
    );
    assert!(handle_a.take_last_error().is_none());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/buffered_between_installs.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"must-not-be-dropped");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn dir_lease_install_newer_epoch_over_pending_op_records_discard() {
    // A NEWER epoch installed over an older epoch that still has a pending op ->
    // the discarded op is reported by take_last_error().
    let server = SharedMockVolumeServer::new(2009);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2009, JobId::new(20, 15), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    let both_entered = BoundedBarrier::new(2);
    let call_idx = Arc::new(AtomicUsize::new(0));
    let release_second = BoundedLatch::new();
    let mut release_guard = ReleaseOnDrop::new({
        let b = Arc::clone(&both_entered);
        let r = Arc::clone(&release_second);
        move || {
            r.signal();
            b.abort();
        }
    });

    let barrier_hook = Arc::clone(&both_entered);
    let idx_hook = Arc::clone(&call_idx);
    let release_hook = Arc::clone(&release_second);
    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::AcquireDirLease { .. } = *req {
            let my_idx = idx_hook.fetch_add(1, Ordering::AcqRel);
            barrier_hook.wait("both concurrent AcquireDirLease RPCs to enter transport hook");
            if my_idx != 0 {
                release_hook.wait("main thread to release second AcquireDirLease RPC");
            }
            return None;
        }
        None
    })));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let m1 = Arc::clone(&mount);
    let tx1 = done_tx.clone();
    let b1 = Arc::clone(&both_entered);
    let r1 = Arc::clone(&release_second);
    let t1 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r1.signal();
            b1.abort();
        });
        let res = m1.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx1.send(res.clone());
        res
    });
    let m2 = Arc::clone(&mount);
    let tx2 = done_tx;
    let b2 = Arc::clone(&both_entered);
    let r2 = Arc::clone(&release_second);
    let t2 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r2.signal();
            b2.abort();
        });
        let res = m2.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx2.send(res.clone());
        res
    });

    let epoch_1 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for first acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("first acquire_dir_lease failed: {e}"));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(epoch_1));

    // Buffer a pending mkdir under the older epoch.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_by_newer_epoch", 0o755)
        .unwrap();

    // Release the second acquire, which receives a strictly newer epoch from the server.
    release_guard.fire();
    let epoch_2 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for second acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("second acquire_dir_lease failed: {e}"));
    let _ = t1.join().unwrap().unwrap();
    let _ = t2.join().unwrap().unwrap();
    assert!(epoch_2 > epoch_1);
    transport.set_hook(None);

    let err = handle
        .take_last_error()
        .expect("installing a newer epoch over a pending op must report it in take_last_error()");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('1'),
        "expected discarded error naming 1 op, got: {msg}"
    );
}

#[test]
fn sync_mount_waits_for_in_flight_dir_batch_flush_and_reports_failure() {
    // Test both transient disconnect failure and stale-epoch revocation while a batch flush
    // is in flight on another thread.
    for fail_with_stale_epoch in [false, true] {
        let vol_id = if fail_with_stale_epoch { 2011 } else { 2010 };
        let server = SharedMockVolumeServer::new(vol_id);
        let blobs = MockBlobStore::new();
        let sb = SandboxVfs::new();
        sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

        let transport = CheckedTransport::new(Arc::clone(&server));
        let mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(vol_id, JobId::new(20, vol_id), PlacementEpoch(1)),
                SharedCheckedTransport(Arc::clone(&transport)),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap(),
        );
        let reg = VolumeFsRegistry::new();
        let handle = VolumeFs::mount_shared_at(
            &sb.vfs,
            &sb.thread,
            sb.ctx,
            b"/vol",
            Arc::clone(&mount),
            MountFlags::EMPTY,
            VolumeFsConfig::default(),
            reg,
        )
        .unwrap();

        // Create /vol/sub before acquiring dir leases so ROOT_INODE (1) < sub_ino.
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
            .unwrap();
        let sub_st = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
        let sub_ino = handle.resolve_vol_ino(sub_st.ino).unwrap();
        assert!(sub_ino > ROOT_INODE);

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        mount.acquire_dir_lease(sub_ino).unwrap();

        // Queue one op under ROOT_INODE and one op under sub_ino.
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/root_op", 0o755)
            .unwrap();
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/sub/sub_op", 0o755)
            .unwrap();

        let t1_entered = BoundedLatch::new();
        let release_t1 = BoundedLatch::new();
        let t2_flushed_root = BoundedLatch::new();
        let mut release_t1_guard = ReleaseOnDrop::new({
            let rel = Arc::clone(&release_t1);
            move || rel.signal()
        });
        let t1_hook_returning = Arc::new(AtomicBool::new(false));
        let first_sub_flush = Arc::new(AtomicBool::new(true));

        let t1_entered_h = Arc::clone(&t1_entered);
        let release_t1_h = Arc::clone(&release_t1);
        let t2_root_h = Arc::clone(&t2_flushed_root);
        let t1_ret_h = Arc::clone(&t1_hook_returning);
        let first_sub_h = Arc::clone(&first_sub_flush);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::PublishDirBatch { dir_inode, .. } = *req {
                if dir_inode == sub_ino {
                    if first_sub_h.swap(false, Ordering::AcqRel) {
                        t1_entered_h.signal();
                        release_t1_h
                            .wait("main thread to release in-flight PublishDirBatch(sub_ino)");
                        t1_ret_h.store(true, Ordering::Release);
                    }
                    if fail_with_stale_epoch {
                        return None; // server had lease revoked -> returns StaleLeaseEpoch
                    }
                    return Some(Err(VolumeClientError::Disconnected(
                        "in-flight batch flush failed".into(),
                    )));
                }
                if dir_inode == ROOT_INODE {
                    t2_root_h.signal();
                    return None;
                }
            }
            None
        })));

        // Thread 1 starts flushing sub_ino and pauses inside PublishDirBatch(sub_ino).
        let (t1_tx, t1_rx) = std::sync::mpsc::channel();
        let m1 = Arc::clone(&mount);
        let t1 = std::thread::spawn(move || {
            let res = m1.fsync_dir(sub_ino);
            let _ = t1_tx.send(res);
        });
        t1_entered.wait("thread 1 to enter PublishDirBatch(sub_ino)");

        // Thread 2 calls sync_mount() while Thread 1 is paused inside PublishDirBatch(sub_ino).
        // Because ROOT_INODE < sub_ino, Thread 2 flushes ROOT_INODE first (signaling
        // t2_flushed_root), which proves pending_batch_roots() already ran while Thread 1 was
        // paused, and then Thread 2 must block on sub_ino until Thread 1 finishes.
        let (t2_tx, t2_rx) = std::sync::mpsc::channel();
        let vfs_handle = Arc::clone(handle.volume_fs());
        let t1_ret_obs = Arc::clone(&t1_hook_returning);
        let t2 = std::thread::spawn(move || {
            let res = vfs_handle.sync_mount();
            let saw_t1_finished = t1_ret_obs.load(Ordering::Acquire);
            let _ = t2_tx.send((res, saw_t1_finished));
        });

        t2_flushed_root
            .wait("thread 2 sync_mount() to flush ROOT_INODE before blocking on sub_ino");

        if fail_with_stale_epoch {
            server.revoke_dir_lease(sub_ino);
        }
        release_t1_guard.fire();

        let t1_res = t1_rx.recv_timeout(TEST_WAIT_TIMEOUT).unwrap_or_else(|e| {
            panic!(
                "timed out waiting for thread 1 fsync_dir(sub_ino) to finish (stale={fail_with_stale_epoch}): {e}"
            )
        });
        t1.join().unwrap();
        assert!(
            t1_res.is_err(),
            "in-flight fsync_dir must fail (stale={fail_with_stale_epoch}), got: {t1_res:?}"
        );

        let (t2_res, saw_t1_finished) =
            t2_rx.recv_timeout(TEST_WAIT_TIMEOUT).unwrap_or_else(|e| {
                panic!(
                    "timed out waiting for thread 2 sync_mount() to finish (stale={fail_with_stale_epoch}): {e}"
                )
            });
        t2.join().unwrap();
        transport.set_hook(None);
        assert!(
            saw_t1_finished,
            "sync_mount() must not return before the in-flight batch flush finishes (stale={fail_with_stale_epoch})"
        );
        let err =
            t2_res.expect_err("sync_mount() must return the failure of the in-flight batch flush");
        let msg = err.to_string();
        if fail_with_stale_epoch {
            assert!(
                msg.contains("discarded"),
                "expected discarded op report on stale-epoch failure, got: {msg}"
            );
        } else {
            assert!(
                msg.contains("1 batched dir op") && msg.contains("unpublished"),
                "expected unpublished batched dir op report on disconnect failure, got: {msg}"
            );
        }
    }
}

#[test]
fn volume_fs_flush_all_and_release_idle_and_has_local_symlinks() {
    let server = SharedMockVolumeServer::new(1802);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1802,
        JobId::new(18, 2),
        false,
    );

    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/dir", 0o755)
        .unwrap();
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/dir/data.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"payload-for-flush")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"data.txt", b"/vol/dir/link")
        .unwrap();
    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/dir/link").unwrap();
    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    handle.flush_all_and_release_idle().unwrap();
    let snap = handle.export_mount_state();
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert!(handle.take_last_error().is_none());
}

#[test]
fn no_such_volume_maps_to_typed_error_and_enoent_in_volume_fs() {
    use rvisor_warden_volume::{WireVolumeError, volume_err_to_errno, wire_code};

    // Wire NO_SUCH_VOLUME must map to the typed VolumeClientError::NoSuchVolume, not Remote.
    let typed = VolumeClientError::from_wire_error(WireVolumeError {
        code: wire_code::NO_SUCH_VOLUME,
        message: "no such volume: 700".into(),
    });
    assert_eq!(typed, VolumeClientError::NoSuchVolume(700));
    assert_eq!(volume_err_to_errno(typed), Errno::ENOENT);
    assert_eq!(
        volume_err_to_errno(VolumeClientError::Remote {
            code: wire_code::NO_SUCH_VOLUME,
            message: "no such volume: 700".into(),
        }),
        Errno::ENOENT
    );

    // Also verify end-to-end through a mounted VolumeFs when a transport RPC returns NoSuchVolume.
    struct FailingVolumeTransport {
        inner: Arc<SharedMockVolumeServer>,
        fail_lookups: AtomicUsize,
    }

    impl VolumeTransport for FailingVolumeTransport {
        fn send_request(
            &self,
            env: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if self.fail_lookups.load(Ordering::Relaxed) > 0
                && matches!(env.request, VolumeRequest::Lookup { .. })
            {
                return Err(VolumeClientError::NoSuchVolume(77));
            }
            self.inner.handle(env)
        }
    }

    let server = SharedMockVolumeServer::new(77);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(FailingVolumeTransport {
        inner: Arc::clone(&server),
        fail_lookups: AtomicUsize::new(0),
    });
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(77, JobId::new(1, 77), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        blobs,
    )
    .expect("mount volume");
    let _handle = VolumeFs::mount_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
    )
    .unwrap();

    transport.fail_lookups.store(1, Ordering::Relaxed);
    let err = sb
        .vfs
        .stat(&sb.thread, sb.ctx, b"/vol/blocked")
        .expect_err("NoSuchVolume during lookup must fail stat");
    assert_eq!(err, Errno::ENOENT);
}

#[test]
fn volume_fs_release_idle_leases_forwards_through_handle_and_fs() {
    let server = SharedMockVolumeServer::new(1820);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1820,
        JobId::new(18, 20),
        true,
    );

    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/sub/file.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"via-vfs-release")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // Pending dir batch keeps dir lease held across release_idle_leases alone.
    handle.release_idle_leases().unwrap();
    assert!(!handle.export_mount_state().held_dir_leases.is_empty());

    // After sync_mount flushes the batch, VolumeFs::release_idle_leases releases the empty lease.
    handle.volume_fs().sync_mount().unwrap();
    handle.volume_fs().release_idle_leases().unwrap();
    let snap = handle.export_mount_state();
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
}

#[test]
fn volume_fs_file_lease_recall_transparent_retry() {
    let server = SharedMockVolumeServer::new(1901);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let job_a = JobId::new(19, 1);
    let job_b = JobId::new(19, 2);

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1901, job_a);
    let handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1901, job_b);
    assert_eq!(
        handle_b.volume_fs().recall_wait_timeout(),
        DEFAULT_RECALL_WAIT_TIMEOUT
    );

    // Mount A creates `/vol/f`, writes bytes while keeping the FD open (holding Exclusive lease).
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"from-mount-a")
        .unwrap();
    let f_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/f")
                .unwrap()
                .ino,
        )
        .unwrap();
    assert!(
        mount_a.file_lease(f_ino).is_some(),
        "Mount A must hold an exclusive file lease before contention"
    );

    // Background thread delays ~35 ms, then polls recalls on Mount A every 10 ms.
    let handled = Arc::new(AtomicUsize::new(0));
    let _poller = RecallPollerGuard::spawn(
        Arc::clone(handle_a.volume_fs()),
        Duration::from_millis(35),
        Duration::from_millis(10),
        Arc::clone(&handled),
    );

    // Mount B opens `/vol/f` for RDWR: must wait transparently across LeasePendingRecall
    // without surfacing EAGAIN, and must observe Mount A's published bytes.
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/f",
            OpenFlags::RDWR,
            0,
        )
        .expect("VolumeFs open(RDWR) must retry transparently on LeasePendingRecall");
    assert_eq!(sb_b.read_all(fd_b), b"from-mount-a");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();
    assert!(
        handled.load(Ordering::Acquire) >= 1,
        "Mount A recall poller must have handled at least one file recall"
    );

    // Mount A acquires an exclusive lease on `/vol/g`; Mount B truncates, renames, and unlinks it
    // while the recall poller releases Mount A's lease.
    let fd_g = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/g",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_g, b"0123456789")
        .unwrap();
    sb_b.vfs
        .truncate(&sb_b.thread, sb_b.ctx, b"/vol/g", 4)
        .expect("VolumeFs truncate must retry transparently on LeasePendingRecall");
    assert_eq!(
        sb_b.vfs
            .stat(&sb_b.thread, sb_b.ctx, b"/vol/g")
            .unwrap()
            .size,
        4
    );

    // Re-acquire exclusive lease on `/vol/g` from Mount A, then Mount B renames and unlinks it.
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_g, b"xy")
        .unwrap();
    sb_b.vfs
        .rename(&sb_b.thread, sb_b.ctx, b"/vol/g", b"/vol/g_renamed", 0)
        .expect("VolumeFs rename must retry transparently on LeasePendingRecall");
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/vol/g_renamed")
        .expect("VolumeFs unlink must retry transparently on LeasePendingRecall");
    assert_eq!(
        sb_b.vfs.stat(&sb_b.thread, sb_b.ctx, b"/vol/g_renamed"),
        Err(Errno::ENOENT)
    );

    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a);
    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_g);
}

#[test]
fn volume_fs_dir_lease_recall_transparent_retry() {
    let server = SharedMockVolumeServer::new(1902);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let job_a = JobId::new(19, 11);
    let job_b = JobId::new(19, 12);

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1902, job_a);
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1902, job_b);

    // Mount A creates `/vol/dir`, acquires a directory lease on it, and buffers a child file.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/dir", 0o755)
        .unwrap();
    let dir_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/dir")
                .unwrap()
                .ino,
        )
        .unwrap();
    mount_a.acquire_dir_lease(dir_ino).unwrap();

    let fd_batched = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/dir/batched.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(
            &sb_a.thread,
            &sb_a.fds,
            fd_batched,
            b"buffered-in-dir-lease",
        )
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_batched).unwrap();
    assert!(
        mount_a.dir_lease(dir_ino).is_some(),
        "Mount A must hold dir lease on /vol/dir"
    );

    // Background poller delays ~35 ms and then polls recalls on Mount A.
    let handled = Arc::new(AtomicUsize::new(0));
    let _poller = RecallPollerGuard::spawn(
        Arc::clone(handle_a.volume_fs()),
        Duration::from_millis(35),
        Duration::from_millis(10),
        Arc::clone(&handled),
    );

    // Mount B performs mkdir, create, rename, and unlink inside `/vol/dir`: all must succeed
    // transparently without surfacing EAGAIN.
    sb_b.vfs
        .mkdir(&sb_b.thread, sb_b.ctx, b"/vol/dir/sub", 0o755)
        .expect("VolumeFs mkdir must retry transparently on DirLeasePendingRecall");
    assert!(
        handled.load(Ordering::Acquire) >= 1,
        "Mount A recall poller must have handled the dir recall"
    );

    // Re-acquire dir lease on `/vol/dir` from Mount A before each contending mutation from B.
    mount_a.acquire_dir_lease(dir_ino).unwrap();
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/dir/from_b.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .expect("VolumeFs create must retry transparently on DirLeasePendingRecall");
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"created-by-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    mount_a.acquire_dir_lease(dir_ino).unwrap();
    sb_b.vfs
        .rename(
            &sb_b.thread,
            sb_b.ctx,
            b"/vol/dir/from_b.txt",
            b"/vol/dir/moved_by_b.txt",
            0,
        )
        .expect("VolumeFs rename must retry transparently on DirLeasePendingRecall");

    mount_a.acquire_dir_lease(dir_ino).unwrap();
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/vol/dir/moved_by_b.txt")
        .expect("VolumeFs unlink must retry transparently on DirLeasePendingRecall");

    // Mount B also sees Mount A's flushed batched file contents.
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/dir/batched.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"buffered-in-dir-lease");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn volume_fs_recall_wait_timeout_bounded_when_holder_silent() {
    let server = SharedMockVolumeServer::new(1903);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let sb_c = SandboxVfs::new();
    let job_a = JobId::new(19, 21);
    let job_b = JobId::new(19, 22);
    let job_c = JobId::new(19, 23);

    let (_mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1903, job_a);

    // Mount A creates `/vol/stuck` and keeps an exclusive file lease with NO recall poller.
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/stuck",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"held-forever")
        .unwrap();
    let stuck_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/stuck")
                .unwrap()
                .ino,
        )
        .unwrap();

    // Mount B has a bounded 80 ms recall wait timeout.
    sb_b.vfs
        .mkdir(&sb_b.thread, sb_b.ctx, b"/vol", 0o755)
        .unwrap();
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1903, job_b, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let handle_b = VolumeFs::mount_shared_at(
        &sb_b.vfs,
        &sb_b.thread,
        sb_b.ctx,
        b"/vol",
        Arc::clone(&mount_b),
        MountFlags::EMPTY,
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::from_millis(80)),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    assert_eq!(
        handle_b.volume_fs().recall_wait_timeout(),
        Duration::from_millis(80)
    );

    // Direct SharedVolumeMount::open still surfaces typed LeasePendingRecall (not swallowed).
    assert!(matches!(
        mount_b.open(
            stuck_ino,
            rvisor_warden_volume::OpenFlags {
                read: false,
                write: true,
                truncate: false,
                append: false,
                requested_lease: None,
            },
        ),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == stuck_ino && holder_job_id == job_a
    ));

    // Through VolumeFs, open(WRONLY) waits up to ~80 ms and then returns Errno::EAGAIN.
    let start = Instant::now();
    let res = sb_b.vfs.open(
        &sb_b.thread,
        sb_b.ctx,
        &sb_b.fds,
        b"/vol/stuck",
        OpenFlags::WRONLY,
        0,
    );
    let elapsed = start.elapsed();
    assert_eq!(res, Err(Errno::EAGAIN));
    assert!(
        elapsed >= Duration::from_millis(60),
        "expected VolumeFs to wait near the 80 ms timeout, elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected bounded timeout without hanging, elapsed={elapsed:?}"
    );

    // Mount C with Duration::ZERO fails immediately with Errno::EAGAIN.
    sb_c.vfs
        .mkdir(&sb_c.thread, sb_c.ctx, b"/vol", 0o755)
        .unwrap();
    let mount_c = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1903, job_c, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let _handle_c = VolumeFs::mount_shared_at(
        &sb_c.vfs,
        &sb_c.thread,
        sb_c.ctx,
        b"/vol",
        mount_c,
        MountFlags::EMPTY,
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::ZERO),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    let start_zero = Instant::now();
    let res_zero = sb_c.vfs.open(
        &sb_c.thread,
        sb_c.ctx,
        &sb_c.fds,
        b"/vol/stuck",
        OpenFlags::WRONLY,
        0,
    );
    assert_eq!(res_zero, Err(Errno::EAGAIN));
    assert!(
        start_zero.elapsed() < Duration::from_millis(100),
        "Duration::ZERO must return EAGAIN immediately"
    );

    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a);
}
