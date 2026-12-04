use crate::harness::*;

// ---------------------------------------------------------------------------
// Test 10: Dir-lease batching on close(2) + sync_mount / sync_file / recall
// ---------------------------------------------------------------------------

#[test]
fn dir_lease_close_batches_without_per_file_rpc_and_publishes_on_sync_or_recall() {
    let server = SharedMockVolumeServer::new(1001);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(10, 1);
    let job_b = JobId::new(10, 2);

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1001, job_a, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();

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
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1001, job_b);

    // 1. Create a subdir and 3 files, write and close them under the active dir lease.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/batch", 0o755)
        .unwrap();
    let files: [(&[u8], &[u8]); 3] = [
        (b"/vol/batch/a.txt", b"alpha-payload"),
        (b"/vol/batch/b.txt", b"bravo-payload-0123456789"),
        (b"/vol/batch/c.txt", b"charlie-payload"),
    ];
    for (path, payload) in files {
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::CREAT | OpenFlags::WRONLY,
                0o644,
            )
            .unwrap();
        assert_eq!(
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, payload)
                .unwrap(),
            payload.len()
        );
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    }

    // Plain close(2) on unpublished dir-lease files must emit ZERO Publish / PublishDirBatch
    // RPCs and ZERO uploader.sync_durable() calls.
    assert_eq!(server.publish_count(), 0);
    assert_eq!(server.publish_dir_batch_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 0);

    // Files remain locally readable with exact bytes via Sandbox A's VolumeFs.
    for (path, payload) in files {
        let rfd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_a.read_all(rfd), payload);
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rfd).unwrap();
    }

    // Sandbox B cannot see the still-batched files yet.
    assert_eq!(
        sb_b.vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                b"/vol/batch/a.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Explicit sync_mount() flushes the entire directory batch in ONE PublishDirBatch RPC
    // and invokes uploader.sync_durable() once.
    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(applied, 4); // 1 mkdir + 3 files
    assert_eq!(server.publish_dir_batch_count(), 1);
    assert_eq!(server.publish_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 1);

    // Sandbox B now reads all 3 files with exact bytes.
    for (path, payload) in files {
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
        assert_eq!(sb_b.read_all(rfd), payload);
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }

    // 2. B:F15.2 sync_file() on an unpublished dir-lease file flushes its parent dir batch
    //    and syncs durably, making it visible to Sandbox B.
    let jfd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/batch/journal.dat",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let j_payload = b"sqlite-rollback-journal-page";
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, jfd, j_payload)
            .unwrap(),
        j_payload.len()
    );
    let j_st = sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, jfd).unwrap();
    let j_vol_ino = handle_a.resolve_vol_ino(j_st.ino).unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, jfd).unwrap();

    // Still batched after close(2).
    assert_eq!(server.publish_dir_batch_count(), 1);
    assert_eq!(blobs.sync_durable_count(), 1);

    handle_a.sync_file(j_vol_ino).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 2);
    assert_eq!(blobs.sync_durable_count(), 2);

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/batch/journal.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), j_payload);
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // 3. Dir-lease recall via poll_and_handle_recalls(true) flushes pending batched files
    //    so Sandbox B observes them with exact bytes.
    let rec_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/batch/recalled.dat",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    let rec_payload = b"flushed-on-dir-lease-recall";
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, rec_fd, rec_payload)
            .unwrap(),
        rec_payload.len()
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rec_fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 2);

    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(server.publish_dir_batch_count(), 3);

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/batch/recalled.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), rec_payload);
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 11: Regular close(2) publishes without sync_durable; sync_file calls sync_durable
// ---------------------------------------------------------------------------

#[test]
fn plain_close_publishes_without_sync_durable_whereas_sync_file_calls_sync_durable() {
    let server = SharedMockVolumeServer::new(1101);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let handle_a = sb_a.mount_volume(b"/vol", &server, &blobs, 1101, JobId::new(11, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1101, JobId::new(11, 2));

    // Plain create + write + close(2) on a non-dir-lease file:
    // MUST publish dirty extents for close-to-open visibility WITHOUT calling sync_durable().
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/regular.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"close-to-open-v1")
            .unwrap(),
        16
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    assert_eq!(server.publish_count(), 1);
    assert_eq!(
        blobs.sync_durable_count(),
        0,
        "plain close(2) must not force uploader.sync_durable()"
    );

    // Sandbox B immediately observes the published bytes (close-to-open visibility).
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/regular.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"close-to-open-v1");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // Explicit sync_file() under RemoteDurable MUST publish AND invoke uploader.sync_durable().
    let wfd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/regular.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, wfd, b"durable-fsync-v2")
            .unwrap(),
        16
    );
    let st = sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, wfd).unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();
    handle_a.sync_file(vol_ino).unwrap();

    assert_eq!(server.publish_count(), 2);
    assert_eq!(
        blobs.sync_durable_count(),
        1,
        "explicit sync_file() under RemoteDurable must call uploader.sync_durable()"
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, wfd).unwrap();
    // Close after already-synced file must not re-publish or re-sync.
    assert_eq!(server.publish_count(), 2);
    assert_eq!(blobs.sync_durable_count(), 1);

    // Sandbox B observes the durable v2 bytes.
    let rfd2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/regular.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd2), b"durable-fsync-v2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd2).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 12: Vfs::fsync and Vfs::fdatasync (Issue #884)
// ---------------------------------------------------------------------------

#[test]
fn vfs_fsync_and_fdatasync_flush_dirty_writes_and_propagate_errors() {
    let server = SharedMockVolumeServer::new(1201);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1201,
        JobId::new(12, 1),
        true,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1201, JobId::new(12, 2));

    // 1. Create file under dir-lease, write dirty bytes, call Vfs::fsync(datasync=false).
    // Must flush dir-lease batch, publish dirty bytes, call sync_durable(), and make data
    // immediately visible to sandbox B BEFORE close().
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/wal.log",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"frame-1-durable")
            .unwrap(),
        15
    );
    assert_eq!(server.publish_dir_batch_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 0);

    let _ = transport_a.take_rpcs();
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .unwrap();
    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::PublishDirBatch),
        "fsync on unpublished dir-lease file must flush dir batch: {rpcs:?}"
    );
    assert_eq!(blobs.sync_durable_count(), 1);
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
        15
    );

    // Sandbox B sees frame-1-durable while Sandbox A still holds fd open.
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/wal.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"frame-1-durable");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // 2. Append more bytes and call Vfs::fsync(datasync=true) (fdatasync).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"+frame-2")
            .unwrap(),
        8
    );
    let _ = transport_a.take_rpcs();
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, true)
        .unwrap();
    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::Publish),
        "fdatasync on published file with dirty bytes must issue Publish RPC: {rpcs:?}"
    );
    assert_eq!(blobs.sync_durable_count(), 2);
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
        23
    );

    let rfd2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/wal.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd2), b"frame-1-durable+frame-2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd2).unwrap();

    // 3. Error propagation from Vfs::fsync: QuotaExceeded -> ENOSPC, Disconnected -> EIO.
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"+err1")
            .unwrap(),
        5
    );
    transport_a.inject_fault(
        RpcTag::Publish,
        VolumeClientError::QuotaExceeded("quota full".into()),
    );
    assert_eq!(
        sb_a.vfs.fsync(&sb_a.thread, &sb_a.fds, fd as i32, false),
        Err(Errno::ENOSPC)
    );

    transport_a.inject_fault(
        RpcTag::Publish,
        VolumeClientError::BlobIo("backing I/O error".into()),
    );
    assert_eq!(
        sb_a.vfs.fsync(&sb_a.thread, &sb_a.fds, fd as i32, true),
        Err(Errno::EIO)
    );

    // Recovery: subsequent fsync succeeds and flushes the dirty bytes.
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // 4. O_PATH fd on VolumeFs rejected with EBADF.
    let opath_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/wal.log",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .fsync(&sb_a.thread, &sb_a.fds, opath_fd as i32, false),
        Err(Errno::EBADF)
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, opath_fd).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 15: truncate / ftruncate / open(O_TRUNC) issue exactly 1 RPC each
// ---------------------------------------------------------------------------

#[test]
fn truncate_ftruncate_and_o_trunc_issue_single_rpc_each() {
    let server = SharedMockVolumeServer::new(1501);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1501,
        JobId::new(15, 1),
        false,
    );

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/trunc.bin",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd, &[0xAB; 64]).unwrap();
    sb.vfs.fsync(&sb.thread, &sb.fds, fd as i32, false).unwrap();

    // 1. Vfs::truncate -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    sb.vfs
        .truncate(&sb.thread, sb.ctx, b"/vol/trunc.bin", 32)
        .unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "Vfs::truncate must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "Vfs::truncate must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/trunc.bin")
            .unwrap()
            .size,
        32
    );

    // 2. Vfs::ftruncate -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 16).unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "Vfs::ftruncate must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "Vfs::ftruncate must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 16);
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // 3. Vfs::open(O_TRUNC) -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    let fd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/trunc.bin",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "open(O_TRUNC) must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "open(O_TRUNC) must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd2).unwrap().size, 0);
    sb.vfs.close(&sb.thread, &sb.fds, fd2).unwrap();
    assert!(handle.take_last_error().is_none());
}

#[test]
fn vfs_dir_lease_truncate_only_publishes_size() {
    for use_sync_mount in [false, true] {
        for close_before_flush in [true, false] {
            for target_size in [4096u64, 5000u64, 16384u64] {
                let server = SharedMockVolumeServer::new(501);
                let blobs = MockBlobStore::new();
                let sb_a = SandboxVfs::new();
                let sb_b = SandboxVfs::new();

                let (mount_a, handle_a) = vfs_mount_shared_with_handle(
                    &sb_a,
                    b"/vol",
                    &server,
                    &blobs,
                    501,
                    JobId::new(1, 1),
                );
                let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 501, JobId::new(1, 2));

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let path_str = format!("/vol/trunc_only_{target_size}.bin");
                let path = path_str.as_bytes();
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, target_size)
                    .unwrap();
                assert_eq!(
                    sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
                    target_size
                );
                assert_eq!(
                    sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap().size,
                    target_size
                );
                let expected = vec![0u8; target_size as usize];
                sb_a.vfs
                    .lseek(&sb_a.thread, &sb_a.fds, fd, SeekFrom::Start(0))
                    .unwrap();
                assert_eq!(sb_a.read_all(fd), expected);

                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }

                if use_sync_mount {
                    handle_a.volume_fs().sync_mount().unwrap();
                } else {
                    handle_a.sync_root().unwrap();
                }

                let ctx = format!(
                    "vfs dir_lease truncate-only (sync_mount={use_sync_mount}, close={close_before_flush}, size={target_size})"
                );
                vfs_verify_second_mount(&sb_b, path, &expected, &ctx);

                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }
        }
    }
}

#[test]
fn vfs_dir_lease_write_extend_shrink_and_reextend() {
    for use_sync_mount in [false, true] {
        for close_before_flush in [true, false] {
            let server = SharedMockVolumeServer::new(502);
            let blobs = MockBlobStore::new();
            let sb_a = SandboxVfs::new();
            let sb_b = SandboxVfs::new();

            let (mount_a, handle_a) = vfs_mount_shared_with_handle(
                &sb_a,
                b"/vol",
                &server,
                &blobs,
                502,
                JobId::new(1, 1),
            );
            let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 502, JobId::new(1, 2));

            mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
            let flush = || {
                if use_sync_mount {
                    handle_a.volume_fs().sync_mount().unwrap();
                } else {
                    handle_a.sync_root().unwrap();
                }
            };

            // 1. Write 100 bytes then extend to 10000.
            {
                let path = b"/vol/w_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &[0xABu8; 100])
                        .unwrap(),
                    100
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 10000)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                let mut expected = vec![0u8; 10000];
                expected[..100].fill(0xAB);
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &expected,
                    &format!(
                        "vfs dir_lease write+extend (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 2. Write 10000 bytes then shrink to 100, and separately shrink to 0.
            for target_size in [100u64, 0u64] {
                let path_str = format!("/vol/w_shrink_{target_size}.bin");
                let path = path_str.as_bytes();
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &payload)
                        .unwrap(),
                    10000
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, target_size)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &payload[..target_size as usize],
                    &format!(
                        "vfs dir_lease write+shrink {target_size} (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 3. Write 10000 -> shrink 100 -> extend 8192 (no stale bytes).
            {
                let path = b"/vol/shrink_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &vec![0xEFu8; 10000])
                        .unwrap(),
                    10000
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 100)
                    .unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 8192)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                let mut expected = vec![0u8; 8192];
                expected[..100].fill(0xEF);
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &expected,
                    &format!(
                        "vfs dir_lease shrink(100)+extend(8192) (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 4. Write 100 -> shrink 0 -> extend 4096 (dirty_pages cleared, then size-only extend).
            {
                let path = b"/vol/shrink0_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &[0xCCu8; 100])
                        .unwrap(),
                    100
                );
                sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, 0).unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &vec![0u8; 4096],
                    &format!(
                        "vfs dir_lease shrink(0)+extend(4096) (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }
        }
    }
}

#[test]
fn vfs_no_dir_lease_truncate_sequences_comparison() {
    for close_before_flush in [true, false] {
        let server = SharedMockVolumeServer::new(503);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let sb_b = SandboxVfs::new();

        let (_mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 503, JobId::new(1, 1));
        let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 503, JobId::new(1, 2));

        // 1. Truncate-only: 4096, 5000, 16384.
        for sz in [4096u64, 5000u64, 16384u64] {
            let path_str = format!("/vol/plain_trunc_{sz}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, sz).unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &vec![0u8; sz as usize],
                &format!("vfs no-dir-lease truncate-only {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 2. Write 100 then extend to 10000.
        {
            let path = b"/vol/plain_w_ext.bin";
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &[0xABu8; 100])
                .unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 10000)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            let mut expected = vec![0u8; 10000];
            expected[..100].fill(0xAB);
            vfs_verify_second_mount(
                &sb_b,
                path,
                &expected,
                &format!("vfs no-dir-lease write+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 3. Write 10000 then shrink to 100 and to 0.
        for sz in [100u64, 0u64] {
            let path_str = format!("/vol/plain_w_shrink_{sz}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &payload)
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, sz).unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &payload[..sz as usize],
                &format!("vfs no-dir-lease write+shrink {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 4. Write 10000 -> shrink 100 -> extend 8192 (both before fsync and after fsync).
        for intermediate_fsync in [false, true] {
            let path_str = format!("/vol/plain_shrink_ext_{intermediate_fsync}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &vec![0xEFu8; 10000])
                .unwrap();
            if intermediate_fsync {
                sb_a.vfs
                    .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
                    .unwrap();
            }
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 100)
                .unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 8192)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            let mut expected = vec![0u8; 8192];
            expected[..100].fill(0xEF);
            vfs_verify_second_mount(
                &sb_b,
                path,
                &expected,
                &format!(
                    "vfs no-dir-lease shrink+extend (fsync={intermediate_fsync}, close={close_before_flush})"
                ),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 5. Write 100 -> shrink 0 -> extend 4096.
        {
            let path = b"/vol/plain_shrink0_ext.bin";
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &[0xCCu8; 100])
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, 0).unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &vec![0u8; 4096],
                &format!("vfs no-dir-lease shrink0+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }
    }
}

#[test]
fn vfs_finding5_stat_fstat_lseek_reflect_local_size_for_shared_write_dirty_inode() {
    let server = SharedMockVolumeServer::new(504);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 504, JobId::new(1, 1));

    let path = b"/vol/shared_dirty_vfs.bin";
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    let st = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();

    // Downgrade mount_a's lease to SharedWrite so getattr takes the fetch_getattr path.
    let h_shared = mount_a
        .open(vol_ino, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .unwrap();
    assert_eq!(
        mount_a.file_lease(vol_ino).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );

    // sb_a writes 5000 bytes locally (unpublished).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd_a, &[0xABu8; 5000])
            .unwrap(),
        5000
    );

    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd_a).unwrap().size,
        5000,
        "finding5 VFS: fstat under SharedWrite must report local_size"
    );
    assert_eq!(
        sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap().size,
        5000,
        "finding5 VFS: stat under SharedWrite must report local_size"
    );
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd_a, SeekFrom::End(0))
            .unwrap(),
        5000,
        "finding5 VFS: lseek(SEEK_END) under SharedWrite must report local_size"
    );

    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a).unwrap();
    mount_a.close(h_shared).unwrap();
}

#[test]
fn vfs_dir_lease_truncate_only_lseek_and_append_before_flush() {
    let server = SharedMockVolumeServer::new(505);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 505, JobId::new(1, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 505, JobId::new(1, 2));

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let path = b"/vol/trunc_seek_append.bin";
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd, SeekFrom::End(0))
            .unwrap(),
        4096
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // Open O_APPEND before flush and append 16 bytes -> must land at offset 4096..4112.
    let fd_app = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd_app, &[0x7Eu8; 16])
            .unwrap(),
        16
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_app).unwrap();

    handle_a.volume_fs().sync_mount().unwrap();
    let mut expected = vec![0u8; 4112];
    expected[4096..4112].fill(0x7E);
    vfs_verify_second_mount(
        &sb_b,
        path,
        &expected,
        "vfs dir_lease truncate-only lseek(SEEK_END) + O_APPEND before flush",
    );
}

#[test]
fn vfs_review2_unlinked_open_size_only_dir_lease_file_fsync_before_flush() {
    let server = SharedMockVolumeServer::new(506);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 506, JobId::new(1, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 506, JobId::new(1, 2));

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let path = b"/vol/unlinked_size_only_fsync.bin";
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
        .unwrap();
    sb_a.vfs.unlink(&sb_a.thread, sb_a.ctx, path).unwrap();

    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .expect("vfs fsync on open unlinked size-only dir-lease file must succeed");

    assert_eq!(handle_a.volume_fs().sync_mount().unwrap(), 2);
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    assert_eq!(
        sb_b.vfs.stat(&sb_b.thread, sb_b.ctx, path).unwrap_err(),
        Errno::ENOENT
    );
}

#[test]
fn vfs_close_reports_lost_dir_lease_size_only_but_succeeds_for_intact_and_unlinked() {
    // 1. Revoked dir lease on a size-only dir-lease file: guest `close(2)` MUST fail with EIO
    //    (matching lost dirty pages and `SharedVolumeMount::close`), and `sync_mount()` still
    //    reports the lost inode at exit.
    {
        let server = SharedMockVolumeServer::new(507);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 507, JobId::new(1, 1));

        let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/lost_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();

        server.revoke_dir_lease(ROOT_INODE);
        server.enqueue_dir_recall(JobId::new(1, 1), ROOT_INODE, dir_epoch);
        let _ = handle_a.poll_and_handle_recalls(true).unwrap();

        assert_eq!(
            sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd),
            Err(Errno::EIO),
            "close(2) of size-only file whose dir lease was revoked must report EIO"
        );
        let sync_err = handle_a
            .volume_fs()
            .sync_mount()
            .expect_err("sync_mount must still report the lost size-only inode");
        assert!(
            sync_err
                .to_string()
                .contains("1 dirty inode(s) still unpublished"),
            "unexpected sync_mount error: {sync_err}"
        );
    }

    // 2. Intact dir lease on a size-only dir-lease file: guest `close(2)` MUST succeed with zero
    //    per-file publish RPCs, and `sync_mount()` publishes size 4096.
    {
        let server = SharedMockVolumeServer::new(508);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let sb_b = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 508, JobId::new(1, 1));
        let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 508, JobId::new(1, 2));

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/intact_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();

        let batches_before = server.publish_dir_batch_count();
        sb_a.vfs
            .close(&sb_a.thread, &sb_a.fds, fd)
            .expect("close(2) of size-only file under intact dir lease must succeed");
        assert_eq!(server.publish_dir_batch_count(), batches_before);

        handle_a.volume_fs().sync_mount().unwrap();
        vfs_verify_second_mount(
            &sb_b,
            path,
            &vec![0u8; 4096],
            "intact dir lease size-only close + sync_mount",
        );
    }

    // 3. Unlinked size-only dir-lease file (both intact batch AND revoked dir lease): guest
    //    `close(2)` MUST succeed, and `flush_all_and_release_idle()` succeeds with empty export.
    for revoke_before_close in [false, true] {
        let vol_id = if revoke_before_close { 510 } else { 509 };
        let server = SharedMockVolumeServer::new(vol_id);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, vol_id, JobId::new(1, 1));

        let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/unlinked_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();
        sb_a.vfs.unlink(&sb_a.thread, sb_a.ctx, path).unwrap();

        if revoke_before_close {
            server.revoke_dir_lease(ROOT_INODE);
            server.enqueue_dir_recall(JobId::new(1, 1), ROOT_INODE, dir_epoch);
            let _ = handle_a.poll_and_handle_recalls(true).unwrap();
        }

        sb_a.vfs
            .close(&sb_a.thread, &sb_a.fds, fd)
            .expect("close(2) of unlinked size-only file must succeed");
        handle_a
            .flush_all_and_release_idle()
            .expect("stop path must succeed after closing unlinked size-only file");
        let snap = handle_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }
}
