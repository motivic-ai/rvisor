use crate::harness::*;

// ---------------------------------------------------------------------------
// Test 1: Single-sandbox full VFS lifecycle on mounted VolumeFs
// ---------------------------------------------------------------------------

#[test]
fn single_sandbox_full_vfs_lifecycle() {
    let server = SharedMockVolumeServer::new(101);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let handle = sb.mount_volume(b"/vol", &server, &blobs, 101, JobId::new(1, 1));

    // Verify VOLUME_FILE_KIND constant is non-colliding.
    assert_eq!(
        VOLUME_FILE_KIND.raw(),
        rvisor_kernel_fs::FileKind::CUSTOM_BASE + 20
    );

    // open(O_CREAT | O_RDWR) + write + pwrite + lseek + read + pread + fstat + stat
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/alpha.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, fd, b"hello world")
            .unwrap(),
        11
    );
    assert_eq!(
        sb.vfs
            .pwrite(&sb.thread, &sb.fds, fd, 6, b"rvisor")
            .unwrap(),
        6
    );

    // lseek to Start(0) and read
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    assert_eq!(sb.read_all(fd), b"hello rvisor");

    // pread does not disturb current offset (which is at EOF = 12)
    let mut pread_buf = [0u8; 6];
    assert_eq!(
        sb.vfs
            .pread(&sb.thread, &sb.fds, fd, 6, &mut pread_buf)
            .unwrap(),
        6
    );
    assert_eq!(&pread_buf, b"rvisor");
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Current(0))
            .unwrap(),
        12
    );
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::End(-6))
            .unwrap(),
        6
    );

    // fstat & stat report live size, mode, and matching inode numbers for locally-created files
    let fst = sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(fst.size, 12);
    assert_eq!(fst.mode & S_IFMT, S_IFREG);
    let st = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt").unwrap();
    assert_eq!(st.size, 12);
    assert_eq!(
        st.ino, fst.ino,
        "stat(path).ino must match fstat(fd).ino for locally-created files"
    );

    // ftruncate shrinks file to 5 bytes
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 5).unwrap();
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 5);

    // close publishes close-to-open state
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // Reopen read-only and verify truncated content persisted
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/alpha.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd), b"hello");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    // chmod / chown / utimens propagate to volume
    sb.vfs
        .chmod(&sb.thread, sb.ctx, b"/vol/alpha.txt", 0o600)
        .unwrap();
    sb.vfs
        .chown(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            Some(1000),
            Some(1000),
            true,
        )
        .unwrap();
    sb.vfs
        .utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            UtimeSpec::Set(2_000_000_000),
            UtimeSpec::Set(3_000_000_000),
            true,
        )
        .unwrap();
    let st2 = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt").unwrap();
    assert_eq!(st2.mode & 0o777, 0o600);
    assert_eq!(st2.uid, 1000);
    assert_eq!(st2.gid, 1000);
    assert_eq!(st2.mtime_ns, 3_000_000_000);

    // mkdir + readdir + rename + symlink/readlink + unlink + rmdir
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let st_dir = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
    assert_eq!(st_dir.mode & S_IFMT, S_IFDIR);

    sb.vfs
        .rename(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            b"/vol/sub/beta.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt"),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/sub/beta.txt")
            .unwrap()
            .size,
        5
    );

    // Symlink & readlink
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"beta.txt", b"/vol/sub/link_beta")
        .unwrap();
    assert_eq!(
        sb.vfs
            .readlink(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
            .unwrap(),
        b"beta.txt"
    );
    let lst = sb
        .vfs
        .lstat(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
        .unwrap();
    assert_eq!(lst.mode & S_IFMT, S_IFLNK);

    assert_eq!(
        sb.list_names(b"/vol/sub"),
        vec![".", "..", "beta.txt", "link_beta"]
    );

    // Unlink symlink + regular file, then rmdir
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
        .unwrap();
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/sub/beta.txt")
        .unwrap();
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub"),
        Err(Errno::ENOENT)
    );

    // Snapshot export & clean unmount
    let snap = handle.export_mount_state();
    assert_eq!(snap.volume_id, 101);
    assert!(handle.take_last_error().is_none());
    handle.unmount(&sb.vfs, &sb.thread, sb.ctx).unwrap();
}

// ---------------------------------------------------------------------------
// Test 2: Two-sandbox close-to-open visibility across independent Vfs instances
// ---------------------------------------------------------------------------

#[test]
fn two_sandbox_close_to_open_visibility() {
    let server = SharedMockVolumeServer::new(202);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 202, JobId::new(1, 10));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 202, JobId::new(1, 20));

    // Sandbox A creates /shared/hello.txt, writes, and closes (publishes!)
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/hello.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"from-sandbox-a")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a).unwrap();

    // Sandbox B opens /shared/hello.txt, reads, verifies fstat, overwrites + truncates, closes
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/hello.txt",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_b.vfs.fstat(&sb_b.thread, &sb_b.fds, fd_b).unwrap().size,
        14
    );
    assert_eq!(sb_b.read_all(fd_b), b"from-sandbox-a");

    sb_b.vfs
        .lseek(&sb_b.thread, &sb_b.fds, fd_b, SeekFrom::Start(0))
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"from-b!")
        .unwrap();
    sb_b.vfs
        .ftruncate(&sb_b.thread, &sb_b.fds, fd_b, 7)
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    // Sandbox A reopens /shared/hello.txt and observes Sandbox B's updated bytes & size!
    let st_a = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/shared/hello.txt")
        .unwrap();
    assert_eq!(st_a.size, 7);
    let fd_a2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/hello.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_a2), b"from-b!");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a2).unwrap();

    // Sandbox A creates /shared/sub/nested.dat; Sandbox B observes via readdir & open
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/shared/sub", 0o755)
        .unwrap();
    let fd_nested = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_nested, b"nested-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_nested).unwrap();

    assert_eq!(
        sb_b.list_names(b"/shared/sub"),
        vec![".", "..", "nested.dat"]
    );
    let fd_b_nested = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b_nested), b"nested-payload");
    sb_b.vfs
        .close(&sb_b.thread, &sb_b.fds, fd_b_nested)
        .unwrap();

    // Sandbox A renames nested.dat -> moved.dat, then unlinks moved.dat; Sandbox B sees ENOENT!
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/shared/sub/nested.dat",
            b"/shared/sub/moved.dat",
            0,
        )
        .unwrap();
    assert_eq!(
        sb_b.vfs.open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );
    let fd_b_moved = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/moved.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b_moved), b"nested-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b_moved).unwrap();

    sb_a.vfs
        .unlink(&sb_a.thread, sb_a.ctx, b"/shared/sub/moved.dat")
        .unwrap();
    assert_eq!(
        sb_b.vfs.open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/moved.dat",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );
}

// ---------------------------------------------------------------------------
// Test 3: Multiple independent VolumeFs mounts in one Vfs
// ---------------------------------------------------------------------------

#[test]
fn multiple_volume_fs_mounts_in_same_vfs() {
    let server1 = SharedMockVolumeServer::new(301);
    let server2 = SharedMockVolumeServer::new(302);
    let blobs1 = MockBlobStore::new();
    let blobs2 = MockBlobStore::new();

    let sb = SandboxVfs::new();
    let registry = VolumeFsRegistry::new();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol1", 0o755).unwrap();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol2", 0o755).unwrap();

    let mount1 = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(301, JobId::new(2, 1), PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server1),
            },
            Arc::clone(&blobs1),
            Arc::clone(&blobs1),
        )
        .unwrap(),
    );
    let mount2 = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(302, JobId::new(2, 1), PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server2),
            },
            Arc::clone(&blobs2),
            Arc::clone(&blobs2),
        )
        .unwrap(),
    );

    let _h1 = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol1",
        Arc::clone(&mount1),
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        Arc::clone(&registry),
    )
    .unwrap();
    let _h2 = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol2",
        Arc::clone(&mount2),
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        Arc::clone(&registry),
    )
    .unwrap();

    // Write distinct files with the same relative path on /vol1 and /vol2
    let fd1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol1/data",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol2/data",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd1, b"volume-one-bytes")
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd2, b"volume-two-different-payload")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd2).unwrap();

    // Verify complete isolation via VFS and directly via each SharedVolumeMount
    let r1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol1/data",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let r2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol2/data",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(r1), b"volume-one-bytes");
    assert_eq!(sb.read_all(r2), b"volume-two-different-payload");
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, r1).unwrap().size, 16);
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, r2).unwrap().size, 28);
    sb.vfs.close(&sb.thread, &sb.fds, r1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, r2).unwrap();

    assert_eq!(mount1.lookup(ROOT_INODE, "data").unwrap().size, 16);
    assert_eq!(mount2.lookup(ROOT_INODE, "data").unwrap().size, 28);
}

// ---------------------------------------------------------------------------
// Test 4: Error handling, negative cases, O_APPEND, and O_TRUNC
// ---------------------------------------------------------------------------

#[test]
fn error_handling_and_open_flags() {
    let server = SharedMockVolumeServer::new(404);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _h = sb.mount_volume(b"/vol", &server, &blobs, 404, JobId::new(3, 1));

    // Non-existent file -> ENOENT
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/does-not-exist",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );

    // Create file and test O_APPEND + negative lseek + read-only write -> EBADF
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd, b"first-").unwrap();
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Current(-100)),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.vfs.lseek(&sb.thread, &sb.fds, fd, SeekFrom::End(-100)),
        Err(Errno::EINVAL)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // O_APPEND appends at end even after lseek(Start(0))
    let afd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    sb.vfs
        .lseek(&sb.thread, &sb.fds, afd, SeekFrom::Start(0))
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, afd, b"second").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, afd).unwrap();

    // Read-only open rejects write with EBADF
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, rfd, b"nope"),
        Err(Errno::EBADF)
    );
    assert_eq!(sb.read_all(rfd), b"first-second");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    // O_TRUNC truncates existing file on open
    let tfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, tfd).unwrap().size, 0);
    sb.vfs.write(&sb.thread, &sb.fds, tfd, b"fresh").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, tfd).unwrap();

    let rfd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd2), b"fresh");
    sb.vfs.close(&sb.thread, &sb.fds, rfd2).unwrap();

    // rmdir on non-empty volume directory (even created by another sandbox!) -> ENOTEMPTY
    let sb2 = SandboxVfs::new();
    let _h2 = sb2.mount_volume(b"/vol", &server, &blobs, 404, JobId::new(3, 2));
    sb2.vfs
        .mkdir(&sb2.thread, sb2.ctx, b"/vol/nonempty", 0o755)
        .unwrap();
    let f2 = sb2
        .vfs
        .open(
            &sb2.thread,
            sb2.ctx,
            &sb2.fds,
            b"/vol/nonempty/child",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb2.vfs.close(&sb2.thread, &sb2.fds, f2).unwrap();

    assert_eq!(
        sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/nonempty"),
        Err(Errno::ENOTEMPTY)
    );
}

// ---------------------------------------------------------------------------
// Test 5: dup()ed FDs — flush publishes without closing OpenHandle until final release
// ---------------------------------------------------------------------------

#[test]
fn duped_fd_flush_and_release_lifecycle() {
    let server = SharedMockVolumeServer::new(505);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 505, JobId::new(5, 1));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 505, JobId::new(5, 2));

    let fd1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/duped.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd2 = sb_a.vfs.dup(&sb_a.thread, &sb_a.fds, fd1).unwrap();
    assert_ne!(fd1, fd2);

    // Write via fd1, then close fd1: `flush` must publish dirty data without closing the
    // underlying `OpenHandle` since fd2 still references the same open file description.
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd1, b"part1-")
            .unwrap(),
        6
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd1).unwrap();

    // Sandbox B can already observe the flushed bytes published when fd1 closed.
    let fd_b1 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/duped.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b1), b"part1-");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b1).unwrap();

    // Continue writing and reading on fd2 (underlying OpenHandle is still live!).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd2, b"part2")
            .unwrap(),
        5
    );
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd2).unwrap().size,
        11
    );
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd2, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    assert_eq!(sb_a.read_all(fd2), b"part1-part2");

    // Closing fd2 triggers final `flush` + `release`, publishing part2 and closing OpenHandle.
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    let fd_b2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/duped.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b2), b"part1-part2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b2).unwrap();
}

// ---------------------------------------------------------------------------
// Test 6: Concurrent O_APPEND writers on one VolumeFs mount are atomic
// ---------------------------------------------------------------------------

#[test]
fn concurrent_o_append_writers_are_atomic() {
    const THREADS: usize = 4;
    const RECORDS_PER_THREAD: usize = 25;
    const RECORD_LEN: usize = 16;

    let server = SharedMockVolumeServer::new(606);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _h = sb.mount_volume(b"/vol", &server, &blobs, 606, JobId::new(6, 1));

    // Create the target log file first.
    let init_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/append.log",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, init_fd).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for tid in 0..THREADS {
        let domain = Arc::clone(&sb.domain);
        let vfs = Arc::clone(&sb.vfs);
        let ctx = sb.ctx;
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let thread = domain.register();
            let fds = FdTable::with_default_limit();
            let fd = vfs
                .open(
                    &thread,
                    ctx,
                    &fds,
                    b"/vol/append.log",
                    OpenFlags::WRONLY | OpenFlags::APPEND,
                    0,
                )
                .unwrap();
            barrier.wait();
            for seq in 0..RECORDS_PER_THREAD {
                let rec = format!("T{tid:02}-SEQ{seq:04}-END\n");
                assert_eq!(rec.len(), RECORD_LEN);
                let n = vfs.write(&thread, &fds, fd, rec.as_bytes()).unwrap();
                assert_eq!(n, RECORD_LEN);
            }
            vfs.close(&thread, &fds, fd).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let expected_total = THREADS * RECORDS_PER_THREAD * RECORD_LEN;
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/append.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.fstat(&sb.thread, &sb.fds, rfd).unwrap().size as usize,
        expected_total
    );
    let data = sb.read_all(rfd);
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    assert_eq!(data.len(), expected_total);
    let (chunks, remainder) = data.as_chunks::<RECORD_LEN>();
    assert!(remainder.is_empty());
    let mut actual_records: Vec<String> = chunks
        .iter()
        .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
        .collect();
    actual_records.sort();

    let mut expected_records = Vec::with_capacity(THREADS * RECORDS_PER_THREAD);
    for tid in 0..THREADS {
        for seq in 0..RECORDS_PER_THREAD {
            expected_records.push(format!("T{tid:02}-SEQ{seq:04}-END\n"));
        }
    }
    expected_records.sort();
    assert_eq!(
        actual_records, expected_records,
        "concurrent O_APPEND must not lose or overwrite any record"
    );
}

// ---------------------------------------------------------------------------
// Test 7: revalidate with an open FD does not clobber re-materialized entry_meta
// ---------------------------------------------------------------------------

#[test]
fn revalidate_with_open_fd_does_not_clobber_rematerialized_entry() {
    let server = SharedMockVolumeServer::new(707);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 707, JobId::new(7, 1));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 707, JobId::new(7, 2));

    // Sandbox A creates /shared/f, writes initial bytes, closes, then keeps `fd_old` open.
    let init_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, init_fd, b"old-v1-data")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, init_fd).unwrap();

    let fd_old = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    // Case 1: Sandbox B unlinks & recreates /shared/f (new vol_ino) with new content.
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/shared/f")
        .unwrap();
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"new-content-from-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    // Sandbox A triggers lookup/revalidate while `fd_old` is still open.
    let st_new = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_new.size, 18);
    let fd_new = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_new), b"new-content-from-b");

    // Closing `fd_old` frees the purged old inode; it MUST NOT clobber the new /shared/f.
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_old).unwrap();

    let st_after = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_after.size, 18);
    assert_eq!(st_after.ino, st_new.ino);

    // Case 2: Sandbox B modifies the SAME vol_ino in place while Sandbox A holds `fd_new`.
    let fd_b2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/f",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b2, b"in-place-update-v3!!")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b2).unwrap();

    // Sandbox A revalidates (same `vol_ino`, new VFS `Handle<Inode>`) while `fd_new` is open.
    let st_v3 = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_v3.size, 20);
    // Close the stale `fd_new` -> must NOT clobber the newly re-materialized inode's entry_meta
    // or backend_to_vol mapping for the same `vol_ino`!
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_new).unwrap();

    let fd_v3 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_v3), b"in-place-update-v3!!");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_v3).unwrap();
}

// ---------------------------------------------------------------------------
// Test 8: Vfs::link is refused with EPERM and leaves the existing inode alone
// ---------------------------------------------------------------------------

#[test]
fn link_is_refused_with_eperm_and_records_nothing() {
    let server = SharedMockVolumeServer::new(808);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let handle = sb.mount_volume(b"/vol", &server, &blobs, 808, JobId::new(8, 1));

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/orig.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"original-payload")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    let listing_before = sb.list_names(b"/vol");
    assert_eq!(listing_before, vec![".", "..", "orig.txt"]);

    // Linking a regular file onto a new name is refused by `!b.allows_hard_links()` -> EPERM;
    // linking onto an existing name hits `exists_in_backing` -> EEXIST.
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/vol/hardlink.txt"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/vol/orig.txt"),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/hardlink.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/orig.txt")
            .unwrap()
            .nlink,
        1
    );
    assert_eq!(sb.list_names(b"/vol"), listing_before);

    // Linking a symlink (not a directory -> hits `!b.allows_hard_links()` -> EPERM) and
    // linking a directory (`is_dir(tmode)` check in `Filesystem::link_inode` -> EPERM).
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"orig.txt", b"/vol/sym")
        .unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let listing_with_sym_and_dir = sb.list_names(b"/vol");
    assert_eq!(
        listing_with_sym_and_dir,
        vec![".", "..", "orig.txt", "sub", "sym"]
    );

    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/sym", b"/vol/sym_link"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/sym_link")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/sub", b"/vol/sub_link"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/sub_link")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );

    // Cross-filesystem links with the root MemFs mounted at `/` fail with EXDEV in both
    // directions (`Vfs::link_at` checks `target.mount != rp.parent.mount` before `link_inode`).
    let outside_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/outside.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, outside_fd).unwrap();

    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/cross_out.txt"),
        Err(Errno::EXDEV)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/cross_out.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/outside.txt", b"/vol/cross_in.txt"),
        Err(Errno::EXDEV)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/cross_in.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );

    assert_eq!(sb.list_names(b"/vol"), listing_with_sym_and_dir);
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/orig.txt")
            .unwrap()
            .nlink,
        1
    );
    let err = handle.take_last_error();
    assert!(err.is_none(), "a refused link records nothing, got {err:?}");

    // Original file must remain intact and readable with its original payload.
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/orig.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd), b"original-payload");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();
}

// ---------------------------------------------------------------------------
// Test 9: Distinct VolumeFsRegistry on same Vfs returns EEXIST cleanly
// ---------------------------------------------------------------------------

#[test]
fn distinct_registry_on_same_vfs_returns_eexist() {
    let server_a = SharedMockVolumeServer::new(901);
    let server_b = SharedMockVolumeServer::new(902);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol_a", 0o755).unwrap();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol_b", 0o755).unwrap();

    let reg_a = VolumeFsRegistry::new();
    let reg_b = VolumeFsRegistry::new();

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(901, JobId::new(9, 1), PlacementEpoch(1)),
            MockTransport { server: server_a },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(902, JobId::new(9, 2), PlacementEpoch(1)),
            MockTransport { server: server_b },
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap(),
    );

    let _h_a = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_a",
        mount_a,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        Arc::clone(&reg_a),
    )
    .expect("first mount with reg_a must succeed");

    // Re-mounting with a different VolumeFsRegistry on the same Vfs must fail with EEXIST
    // rather than panicking or silently dispatching to the wrong registry.
    let err = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_b",
        Arc::clone(&mount_b),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_b,
    )
    .err()
    .expect("distinct registry on same Vfs must fail");
    assert_eq!(err, Errno::EEXIST);

    // Mounting the second volume with the SAME registry succeeds cleanly.
    let _h_b = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_b",
        mount_b,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_a,
    )
    .expect("second mount sharing reg_a must succeed");
}
