use crate::harness::*;

// ---------------------------------------------------------------------------
// Test 13: Lock-free fallible FsBacking mutation hooks (Issue #719)
// ---------------------------------------------------------------------------

#[test]
fn backing_mutation_hooks_run_lock_free_and_propagate_errors_without_phantom_dentries() {
    let server = SharedMockVolumeServer::new(1301);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1301,
        JobId::new(13, 1),
        false,
    );

    // 1. Create failure (QuotaExceeded -> ENOSPC): no phantom dentry left in VFS.
    transport.inject_fault(
        RpcTag::Create,
        VolumeClientError::QuotaExceeded("volume full".into()),
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_space.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/no_space.txt"),
        Err(Errno::ENOENT)
    );

    // 2. Mkdir failure (QuotaExceeded -> ENOSPC): no phantom directory left in VFS.
    transport.inject_fault(
        RpcTag::Mkdir,
        VolumeClientError::QuotaExceeded("inode quota".into()),
    );
    assert_eq!(
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/no_space_dir", 0o755),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/no_space_dir"),
        Err(Errno::ENOENT)
    );

    // 3. Special file mknod (FIFO) rejected with EOPNOTSUPP without phantom dentry.
    assert_eq!(
        sb.vfs
            .mknod(&sb.thread, sb.ctx, b"/vol/my_fifo", S_IFIFO | 0o644, 0),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/my_fifo"),
        Err(Errno::ENOENT)
    );

    // 4. Create valid file + directory (CheckedTransport asserts held_lock_count() == 0 on every RPC).
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/a.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"0123456789")
        .unwrap();
    sb.vfs.fsync(&sb.thread, &sb.fds, fd as i32, false).unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/dir", 0o755)
        .unwrap();

    // 5. Unlink / rmdir / rename failures (PermissionDenied -> EACCES): entries stay intact.
    transport.inject_fault(
        RpcTag::Unlink,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/a.txt"),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").is_ok());

    transport.inject_fault(
        RpcTag::Unlink,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/dir"),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/dir").is_ok());

    transport.inject_fault(
        RpcTag::Rename,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/a.txt", b"/vol/b.txt", 0),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").is_ok());
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/b.txt"),
        Err(Errno::ENOENT)
    );

    // 6. Metadata mutation failures (chmod, chown, utimens, truncate, ftruncate, O_TRUNC):
    // exact EACCES returned and local VFS inode metadata stays untouched.
    let before = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap();

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.chmod(&sb.thread, sb.ctx, b"/vol/a.txt", 0o600),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().mode,
        before.mode
    );

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs
            .chown(&sb.thread, sb.ctx, b"/vol/a.txt", Some(1234), None, true),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().uid,
        before.uid
    );

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            UtimeSpec::Set(999_000_000),
            UtimeSpec::Set(999_000_000),
            true,
        ),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/a.txt")
            .unwrap()
            .mtime_ns,
        before.mtime_ns
    );

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.truncate(&sb.thread, sb.ctx, b"/vol/a.txt", 4),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().size,
        10
    );

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 2),
        Err(Errno::EACCES)
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 10);

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/a.txt",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        ),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().size,
        10
    );

    // 7. Happy-path mutations succeed lock-free across all hooks.
    sb.vfs
        .chmod(&sb.thread, sb.ctx, b"/vol/a.txt", 0o600)
        .unwrap();
    sb.vfs
        .chown(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            Some(1000),
            Some(1001),
            true,
        )
        .unwrap();
    sb.vfs
        .utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            UtimeSpec::Set(500_000_000),
            UtimeSpec::Set(600_000_000),
            true,
        )
        .unwrap();
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 5).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/a.txt", b"/vol/b.txt", 0)
        .unwrap();
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/b.txt").unwrap();
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/dir").unwrap();

    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 14: RENAME_EXCHANGE unsupported & RENAME_NOREPLACE checks backing
// ---------------------------------------------------------------------------

#[test]
fn rename_flags_exchange_unsupported_and_noreplace_checks_backing() {
    let server = SharedMockVolumeServer::new(1401);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1401,
        JobId::new(14, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1401, JobId::new(14, 2));

    let fd1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd1, b"one")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd1).unwrap();

    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/two.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"two")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    // RENAME_EXCHANGE -> rejected by VFS on lookup-backed filesystems with EINVAL (0 RPCs),
    // and both files remain intact.
    let _ = transport_a.take_rpcs();
    assert_eq!(
        sb_a.vfs.rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/one.txt",
            b"/vol/two.txt",
            RENAME_EXCHANGE,
        ),
        Err(Errno::EINVAL)
    );
    assert!(
        !transport_a.take_rpcs().contains(&RpcTag::Rename),
        "RENAME_EXCHANGE must not issue a Rename RPC"
    );
    let r1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r1), b"one");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r1).unwrap();

    // Sandbox B creates a remote-only target `/vol/remote_target.txt` uncached in Sandbox A.
    let fdb = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/remote_target.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fdb, b"remote-dst")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fdb).unwrap();

    // RENAME_NOREPLACE in Sandbox A must detect the remote-only target and return EEXIST.
    assert_eq!(
        sb_a.vfs.rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/one.txt",
            b"/vol/remote_target.txt",
            RENAME_NOREPLACE,
        ),
        Err(Errno::EEXIST)
    );

    // Source and remote target both remain intact.
    let r_src = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r_src), b"one");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r_src).unwrap();

    let r_dst = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/remote_target.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r_dst), b"remote-dst");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r_dst).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 16: Symlink lifecycle through the shared namespace
// ---------------------------------------------------------------------------

#[test]
fn symlink_lifecycle_uses_volume_namespace() {
    let server = SharedMockVolumeServer::new(1601);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1601,
        JobId::new(16, 1),
        false,
    );

    let reader = SandboxVfs::new();
    let _reader_mount = reader.mount_volume(b"/vol", &server, &blobs, 1601, JobId::new(16, 2));
    let target = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/target.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, target, b"shared data")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, target).unwrap();

    let _ = transport.take_rpcs();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/sym_a")
        .unwrap();
    assert_eq!(
        sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/sym_a").unwrap(),
        b"target.txt"
    );
    assert_eq!(
        sb.vfs.symlink(&sb.thread, sb.ctx, b"other", b"/vol/sym_a"),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        reader
            .vfs
            .readlink(&reader.thread, reader.ctx, b"/vol/sym_a")
            .unwrap(),
        b"target.txt"
    );
    let fd = reader
        .vfs
        .open(
            &reader.thread,
            reader.ctx,
            &reader.fds,
            b"/vol/sym_a",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(reader.read_all(fd), b"shared data");
    reader.vfs.close(&reader.thread, &reader.fds, fd).unwrap();
    let dir = reader
        .vfs
        .open(
            &reader.thread,
            reader.ctx,
            &reader.fds,
            b"/vol",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let entries = reader
        .vfs
        .readdir(&reader.thread, &reader.fds, dir, 128)
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.name == b"sym_a" && e.d_type == rvisor_kernel_fs::DT_LNK)
    );
    reader.vfs.close(&reader.thread, &reader.fds, dir).unwrap();
    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/sym_a", b"/vol/sym_b", 0)
        .unwrap();
    assert_eq!(
        sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/sym_b").unwrap(),
        b"target.txt"
    );
    assert_eq!(
        reader
            .vfs
            .readlink(&reader.thread, reader.ctx, b"/vol/sym_b")
            .unwrap(),
        b"target.txt"
    );
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/sym_b").unwrap();
    assert_eq!(
        sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/sym_b"),
        Err(Errno::ENOENT)
    );

    assert_eq!(
        reader.vfs.lstat(&reader.thread, reader.ctx, b"/vol/sym_b"),
        Err(Errno::ENOENT)
    );
    let rpcs = transport.take_rpcs();
    for op in [RpcTag::Symlink, RpcTag::Rename, RpcTag::Unlink] {
        assert!(rpcs.contains(&op), "missing {op:?} in {rpcs:?}");
    }
    assert!(handle.take_last_error().is_none());
}

#[test]
fn symlink_survives_the_mounts_own_changes_in_its_directory() {
    let server = SharedMockVolumeServer::new(1652);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1652, JobId::new(16, 53));

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    let sym_is_there = |after: &str| {
        assert_eq!(
            sb.vfs
                .readlink(&sb.thread, sb.ctx, b"/vol/d/sym")
                .unwrap_or_else(|e| panic!("symlink lost after {after}: {e:?}")),
            b"target.txt"
        );
    };

    // Each of these changes the directory's link count or mtime at the service.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/d/x", 0o755)
        .unwrap();
    sym_is_there("mkdir");

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/d/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sym_is_there("create");
    sb.vfs.write(&sb.thread, &sb.fds, fd, b"data").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    sym_is_there("write and close");

    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/d/f", b"/vol/d/g", 0)
        .unwrap();
    sym_is_there("rename");
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/g").unwrap();
    sym_is_there("unlink");
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/d/x").unwrap();
    sym_is_there("rmdir");
}

#[test]
fn working_directory_survives_changes_under_it_by_this_mount_and_another() {
    let server = SharedMockVolumeServer::new(1654);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1654, JobId::new(16, 56));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1654, JobId::new(16, 57), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let lstat = |path: &[u8]| sb.vfs.lstat(&sb.thread, sb.ctx, path);
    let mkdir = |path: &[u8]| sb.vfs.mkdir(&sb.thread, sb.ctx, path, 0o755);
    // `stat` of the directory by path shows the link count and mtime the service has.
    let stat_is_the_services = |path: &[u8], name: &str, nlink: u32| {
        let stat = lstat(path).unwrap();
        let attr = other.lookup(ROOT_INODE, name).unwrap();
        assert_eq!(attr.nlink, nlink, "{name} at the service");
        assert_eq!(
            (stat.nlink, stat.mtime_ns),
            (attr.nlink, attr.mtime_unix_ms * 1_000_000),
            "stat of {name}"
        );
    };

    // The mount's own change, then a walk through the directory by its absolute path.
    mkdir(b"/vol/d").unwrap();
    sb.vfs.chdir(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    mkdir(b"x").unwrap();
    lstat(b"/vol/d/x").unwrap();
    lstat(b"x").expect("working directory lost after the mount's own mkdir");
    mkdir(b"y").expect("working directory lost after the mount's own mkdir");
    stat_is_the_services(b"/vol/d", "d", 4);

    // Another mount's change, with entries cached under the directory.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other.mkdir(d.inode, "remote", 0o755, 0, 0).unwrap();
    stat_is_the_services(b"/vol/d", "d", 5);
    lstat(b"remote").expect("working directory lost after another mount's mkdir");
    mkdir(b"z").expect("working directory lost after another mount's mkdir");
    stat_is_the_services(b"/vol/d", "d", 6);

    // The same with nothing cached under the directory.
    mkdir(b"/vol/e").unwrap();
    sb.vfs.chdir(&sb.thread, sb.ctx, b"/vol/e").unwrap();
    let e = other.lookup(ROOT_INODE, "e").unwrap();
    other.mkdir(e.inode, "remote", 0o755, 0, 0).unwrap();
    stat_is_the_services(b"/vol/e", "e", 3);
    lstat(b"remote").expect("working directory with nothing cached lost");
    mkdir(b"z").expect("working directory with nothing cached lost");
    stat_is_the_services(b"/vol/e", "e", 4);
}

#[test]
fn directory_takes_another_mounts_chmod_in_place_and_is_replaced_when_its_name_is_another_inode() {
    let server = SharedMockVolumeServer::new(1653);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1653, JobId::new(16, 54));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1653, JobId::new(16, 55), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    let first = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();

    // Another mount changes the mode: the directory is kept, with the new permission bits.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other
        .setattr(d.inode, Some(0o700), None, None, None, None, None)
        .unwrap();
    let chmodded = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    assert_eq!(chmodded.ino, first.ino);
    assert_eq!(chmodded.mode & 0o777, 0o700);
    assert_eq!(
        sb.vfs
            .readlink(&sb.thread, sb.ctx, b"/vol/d/sym")
            .expect("a chmod by another mount dropped what was cached under the directory"),
        b"target.txt"
    );
    // Nothing stays cached under the directory: until #1984 the kernel does not detach a
    // stale directory that has a cached child.
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap();

    // Another mount replaces the directory with a new one under the same name.
    other.unlink(ROOT_INODE, "d", true).unwrap();
    let replacement = other.mkdir(ROOT_INODE, "d", 0o755, 0, 0).unwrap();
    let replaced = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    assert_eq!(replaced.ino, replacement.inode);
    assert_ne!(replaced.ino, first.ino);
}

#[test]
fn kept_directory_revalidates_again_after_its_attributes_change() {
    let server = SharedMockVolumeServer::new(1651);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1651, JobId::new(16, 51));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1651, JobId::new(16, 52), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/d/child", 0o755)
        .unwrap();

    // Another mount changes the directory's attributes while it has a cached child here.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other
        .setattr(d.inode, Some(0o750), None, None, None, None, None)
        .unwrap();

    // The first walk sees the change. Whether or not the kernel detaches the directory, the
    // record must describe the entry again afterwards.
    sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d/child").unwrap();

    // So a symlink made under it now survives later walks through the directory.
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    for _ in 0..3 {
        sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d/child").unwrap();
        assert_eq!(
            sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap(),
            b"target.txt"
        );
    }
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap();
}

// ---------------------------------------------------------------------------
// Test 17: Cross-mount visibility when a rename replaces a regular file or symlink
// ---------------------------------------------------------------------------

#[test]
fn symlink_and_real_file_cross_overwrites_stay_consistent() {
    let server = SharedMockVolumeServer::new(1701);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1701,
        JobId::new(17, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1701, JobId::new(17, 2));

    // Replace a regular file with a dangling symlink.
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_victim.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"victim-bytes")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    sb_a.vfs
        .symlink(&sb_a.thread, sb_a.ctx, b"new-target", b"/vol/sym_src")
        .unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/sym_src",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();

    assert_eq!(
        sb_a.vfs
            .readlink(&sb_a.thread, sb_a.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"new-target"
    );
    assert_eq!(
        sb_b.vfs
            .stat(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt"),
        Err(Errno::ENOENT),
        "following the dangling replacement fails"
    );

    assert_eq!(
        sb_b.vfs
            .readlink(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"new-target"
    );

    // Replace the symlink with a different symlink.
    sb_a.vfs
        .symlink(&sb_a.thread, sb_a.ctx, b"sym2-target", b"/vol/sym_2")
        .unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/sym_2",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .readlink(&sb_a.thread, sb_a.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"sym2-target"
    );

    assert_eq!(
        sb_b.vfs
            .readlink(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"sym2-target"
    );
    // Replace that symlink with a regular file.
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_mover.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"mover-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/real_mover.txt",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();
    let rfd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_victim.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(rfd_a), b"mover-payload");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rfd_a).unwrap();

    let rfd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/real_victim.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd_b), b"mover-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd_b).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 18: Concurrent renames to the same destination never cross-wire inode mappings
// ---------------------------------------------------------------------------

#[test]
fn concurrent_renames_to_same_destination_do_not_cross_wire_inodes() {
    let server = SharedMockVolumeServer::new(1801);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1801,
        JobId::new(18, 1),
        false,
    );

    for round in 0..16u32 {
        let path_a = format!("/vol/src_a_{round}.txt");
        let path_b = format!("/vol/src_b_{round}.txt");
        let path_dst = format!("/vol/dst_{round}.txt");
        let payload_a = format!("payload-A-round-{round:02}");
        let payload_b = format!("payload-B-round-{round:02}!!");

        for (p, data) in [(&path_a, &payload_a), (&path_b, &payload_b)] {
            let fd = sb
                .vfs
                .open(
                    &sb.thread,
                    sb.ctx,
                    &sb.fds,
                    p.as_bytes(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    0o644,
                )
                .unwrap();
            sb.vfs
                .write(&sb.thread, &sb.fds, fd, data.as_bytes())
                .unwrap();
            sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
        }
        let st_a = sb.vfs.stat(&sb.thread, sb.ctx, path_a.as_bytes()).unwrap();
        let st_b = sb.vfs.stat(&sb.thread, sb.ctx, path_b.as_bytes()).unwrap();
        assert_ne!(st_a.ino, st_b.ino);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut threads = Vec::with_capacity(2);
        for src in [path_a.clone(), path_b.clone()] {
            let domain = Arc::clone(&sb.domain);
            let vfs = Arc::clone(&sb.vfs);
            let ctx = sb.ctx;
            let dst = path_dst.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let thread = domain.register();
                barrier.wait();
                vfs.rename(&thread, ctx, src.as_bytes(), dst.as_bytes(), 0)
            }));
        }
        for t in threads {
            t.join().unwrap().unwrap();
        }

        let dst_st = sb
            .vfs
            .stat(&sb.thread, sb.ctx, path_dst.as_bytes())
            .unwrap();
        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                path_dst.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        let bytes = sb.read_all(rfd);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        if dst_st.ino == st_a.ino {
            assert_eq!(bytes, payload_a.as_bytes());
            assert_eq!(handle.resolve_vol_ino(st_a.ino), Some(st_a.ino));
        } else {
            assert_eq!(dst_st.ino, st_b.ino);
            assert_eq!(bytes, payload_b.as_bytes());
            assert_eq!(handle.resolve_vol_ino(st_b.ino), Some(st_b.ino));
        }
    }
    assert!(handle.take_last_error().is_none());
}

#[test]
fn cold_lookup_new_name_racing_rename_cleans_up_after_unlink() {
    let server = SharedMockVolumeServer::new(1863);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1863, JobId::new(18, 63), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let session_id = mount.session_info().session_id;
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        VolumeFsRegistry::new(),
    )
    .unwrap();

    // Helper: create a file, write payload, close, and return its VFS inode number.
    let create_file = |path: &[u8], payload: &[u8]| -> u64 {
        let fd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                path,
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        assert_eq!(
            sb.vfs.write(&sb.thread, &sb.fds, fd, payload).unwrap(),
            payload.len()
        );
        let st = sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
        st.ino
    };

    struct ThreadJoinGuard<T, F: FnOnce()> {
        handle: Option<std::thread::JoinHandle<T>>,
        on_drop: Option<F>,
    }

    impl<T, F: FnOnce()> ThreadJoinGuard<T, F> {
        fn new(handle: std::thread::JoinHandle<T>, on_drop: F) -> Self {
            Self {
                handle: Some(handle),
                on_drop: Some(on_drop),
            }
        }

        fn join(mut self) -> T {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            self.handle
                .take()
                .expect("thread handle present")
                .join()
                .expect("thread B must not panic")
        }
    }

    impl<T, F: FnOnce()> Drop for ThreadJoinGuard<T, F> {
        fn drop(&mut self) {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    // Interleaving 1: pause B's cold Lookup("new_a.txt") before the service answers, run
    // A's rename("old_a.txt" -> "new_a.txt") to completion, then release B's Lookup.
    // On `main`, A's rename has already inserted "new_a.txt" in the local dentry cache, so
    // `lookup_child_pinned` finds the moved dentry under `parent_guard` and discards B's
    // lookup without calling `on_inode_materialized`.
    {
        let payload = b"rename-race-payload-interleaving-1";
        let ino = create_file(b"/vol/old_a.txt", payload);

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let paused_once = Arc::new(AtomicBool::new(false));

        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let paused_once_h = Arc::clone(&paused_once);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::Lookup { name, .. } = req
                && name == "new_a.txt"
                && !paused_once_h.swap(true, Ordering::AcqRel)
            {
                b_in_lookup_h.signal();
                release_b_h.wait("main thread to release B's Lookup(new_a.txt)");
            }
            None
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_a.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                move || release_b.signal()
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_a.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_a.txt", b"/vol/new_a.txt", 0)
            .unwrap();
        let b_res = t_b.join();
        transport.set_hook(None);

        let st_b = b_res.expect("thread B stat after completed rename must see moved entry");
        assert_eq!(st_b.ino, ino);

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_a.txt"),
            Err(Errno::ENOENT)
        );
        let st_new = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_a.txt")
            .expect("moved file reachable under new name");
        assert_eq!(st_new.ino, ino);

        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_a.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        sb.vfs
            .unlink(&sb.thread, sb.ctx, b"/vol/new_a.txt")
            .unwrap();
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino}: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    // Interleaving 2: pause B's cold Lookup("new_b.txt") before the service answers; let A's
    // Rename RPC commit on the service and pause before returning from `rename_entry_in_backing`
    // (so `entry_meta` still says "old_b.txt"); release B's Lookup and let B finish before A
    // runs `rename_inner` + `on_entry_renamed`. With #1845 on `main`, A holds the pending name
    // mark for "new_b.txt" across `rename_entry_in_backing`, so B's lookup is discarded with
    // ENOENT under `parent_guard` without materializing a second dentry.
    {
        let payload = b"rename-race-payload-interleaving-2";
        let ino = create_file(b"/vol/old_b.txt", payload);

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let b_finished = BoundedLatch::new();
        let lookup_paused = Arc::new(AtomicBool::new(false));
        let rename_paused = Arc::new(AtomicBool::new(false));

        let server_h = Arc::clone(&server);
        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let b_finished_h = Arc::clone(&b_finished);
        let lookup_paused_h = Arc::clone(&lookup_paused);
        let rename_paused_h = Arc::clone(&rename_paused);
        transport.set_hook(Some(Arc::new(move |req| match req {
            VolumeRequest::Lookup { name, .. }
                if name == "new_b.txt" && !lookup_paused_h.swap(true, Ordering::AcqRel) =>
            {
                b_in_lookup_h.signal();
                release_b_h.wait("thread A to finish service Rename before B Lookup");
                None
            }
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } if old_name == "old_b.txt"
                && new_name == "new_b.txt"
                && !rename_paused_h.swap(true, Ordering::AcqRel) =>
            {
                let res = server_h.handle(VolumeRequestEnvelope {
                    session_id,
                    seq: 9999,
                    request: VolumeRequest::Rename {
                        old_parent: *old_parent,
                        old_name: old_name.clone(),
                        new_parent: *new_parent,
                        new_name: new_name.clone(),
                    },
                });
                release_b_h.signal();
                b_finished_h.wait("thread B to finish lookup before A commits rename locally");
                Some(res)
            }
            _ => None,
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let b_finished_t = Arc::clone(&b_finished);
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let _done = ReleaseOnDrop::new(move || b_finished_t.signal());
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_b.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                let b_finished = Arc::clone(&b_finished);
                move || {
                    release_b.signal();
                    b_finished.signal();
                }
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_b.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_b.txt", b"/vol/new_b.txt", 0)
            .unwrap();
        let b_res = t_b.join();
        transport.set_hook(None);

        assert_eq!(
            b_res,
            Err(Errno::ENOENT),
            "thread B stat while rename holds the pending name mark must return ENOENT"
        );

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_b.txt"),
            Err(Errno::ENOENT)
        );
        let st_new = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_b.txt")
            .expect("moved file reachable under new name");
        assert_eq!(st_new.ino, ino);

        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_b.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        sb.vfs
            .unlink(&sb.thread, sb.ctx, b"/vol/new_b.txt")
            .unwrap();
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino}: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    // Interleaving 3: pause B's cold Lookup("new_c.txt"), run A's rename, let a second mount
    // update attributes of "new_c.txt", then release B. `lookup_child_pinned` discards B's
    // lookup via `find_child_under_parent_lock` without `on_inode_materialized`. Because B's
    // discarded lookup must NOT overwrite `entry_meta`, the next `stat("/vol/new_c.txt")`
    // still revalidates false and refreshes the inode's size to `updated_payload.len()`.
    // When the second mount then unlinks "new_c.txt" and `sb` purges the stale dentry (freeing
    // the inode via `on_inode_free_with_thread` without `on_entry_removed`), nothing may leak.
    {
        let sb_remote = SandboxVfs::new();
        let _remote_handle =
            sb_remote.mount_volume(b"/vol", &server, &blobs, 1863, JobId::new(18, 64));

        let ino = create_file(b"/vol/old_c.txt", b"v1");

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let paused_once = Arc::new(AtomicBool::new(false));

        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let paused_once_h = Arc::clone(&paused_once);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::Lookup { name, .. } = req
                && name == "new_c.txt"
                && !paused_once_h.swap(true, Ordering::AcqRel)
            {
                b_in_lookup_h.signal();
                release_b_h.wait("main thread to release B's Lookup(new_c.txt)");
            }
            None
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_c.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                move || release_b.signal()
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_c.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_c.txt", b"/vol/new_c.txt", 0)
            .unwrap();

        // Second mount modifies the moved file so B's Lookup returns updated attributes.
        let r_fd = sb_remote
            .vfs
            .open(
                &sb_remote.thread,
                sb_remote.ctx,
                &sb_remote.fds,
                b"/vol/new_c.txt",
                OpenFlags::RDWR | OpenFlags::TRUNC,
                0,
            )
            .unwrap();
        let updated_payload = b"v2-updated-by-remote";
        assert_eq!(
            sb_remote
                .vfs
                .write(&sb_remote.thread, &sb_remote.fds, r_fd, updated_payload)
                .unwrap(),
            updated_payload.len()
        );
        sb_remote
            .vfs
            .close(&sb_remote.thread, &sb_remote.fds, r_fd)
            .unwrap();

        let b_res = t_b.join();
        transport.set_hook(None);

        let st_b = b_res.expect("thread B stat after completed rename must see moved entry");
        assert_eq!(st_b.ino, ino);

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_c.txt"),
            Err(Errno::ENOENT)
        );
        let st_refreshed = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_c.txt")
            .expect("moved file stat must succeed");
        assert_eq!(st_refreshed.ino, ino);
        assert_eq!(
            st_refreshed.size,
            updated_payload.len() as u64,
            "stat after discarded lookup must revalidate false and refresh remote size"
        );
        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_c.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), updated_payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        // Remote unlink + local stat purges the stale dentry and frees the inode via
        // `on_inode_free_with_thread` without `on_entry_removed`.
        sb_remote
            .vfs
            .unlink(&sb_remote.thread, sb_remote.ctx, b"/vol/new_c.txt")
            .unwrap();
        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/new_c.txt"),
            Err(Errno::ENOENT)
        );
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino} after remote-unlink purge: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    assert!(handle.take_last_error().is_none());
}
