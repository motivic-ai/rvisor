#![forbid(unsafe_code)]

//! Package W1 `tmpfs` and `devfs` integration tests.

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    OpenFlags, S_IFCHR, S_IFMT, S_ISVTX, TIOCGPTN, TIOCSPTLCK, TmpFsConfig, UtimeSpec, makedev,
};

use ipc_devfs_common::{TestEnv, test_host};

#[test]
fn tmpfs_quotas_enospc_truncate_chmod_utimens_and_open_unlinked() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/tmp", 0o755)
        .unwrap();

    // Cap at 4096 content bytes and 5 total inodes (root + 4 entries).
    let tmp = env
        .vfs
        .mount_tmpfs(
            &env.thread,
            env.fs_ctx,
            b"/tmp",
            TmpFsConfig::with_limits(Some(4096), Some(5)),
        )
        .unwrap();

    let root_st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp").unwrap();
    assert_eq!(root_st.mode & 0o7777, 0o1777);
    assert_ne!(root_st.mode & S_ISVTX, 0);
    assert_eq!(tmp.used_inodes(), 1);
    assert_eq!(tmp.used_bytes(), 0);

    // Create 4 inodes: file a, dir d, symlink s, file b -> hits cap 5!
    let fd_a = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/tmp/a",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/tmp/d", 0o755)
        .unwrap();
    env.vfs
        .symlink(&env.thread, env.fs_ctx, b"/tmp/a", b"/tmp/s")
        .unwrap();
    let fd_b = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/tmp/b",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(tmp.used_inodes(), 5);

    // 6th inode rejected with ENOSPC (both file and mkdir)!
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/tmp/c",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        env.vfs.mkdir(&env.thread, env.fs_ctx, b"/tmp/d2", 0o755),
        Err(Errno::ENOSPC)
    );

    // Hard link reuses an existing inode -> succeeds even at max_inodes!
    env.vfs
        .link(&env.thread, env.fs_ctx, b"/tmp/a", b"/tmp/a_link")
        .unwrap();
    assert_eq!(tmp.used_inodes(), 5);

    // Rename succeeds even at max_inodes!
    env.vfs
        .rename(&env.thread, env.fs_ctx, b"/tmp/a_link", b"/tmp/a_moved", 0)
        .unwrap();

    // Byte quota: write 3000 + 1096 = 4096 bytes -> 1 more byte returns ENOSPC!
    let d3000 = vec![b'A'; 3000];
    let d1096 = vec![b'B'; 1096];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, fd_a, &d3000).unwrap(),
        3000
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, fd_b, &d1096).unwrap(),
        1096
    );
    assert_eq!(tmp.used_bytes(), 4096);
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, fd_b, b"X"),
        Err(Errno::ENOSPC)
    );
    assert_eq!(tmp.used_bytes(), 4096);

    // Truncate up past max_bytes fails with ENOSPC; ftruncate down frees bytes!
    assert_eq!(
        env.vfs.truncate(&env.thread, env.fs_ctx, b"/tmp/a", 3001),
        Err(Errno::ENOSPC)
    );
    env.vfs
        .ftruncate(&env.thread, &env.fds, fd_a, 1000)
        .unwrap();
    assert_eq!(tmp.used_bytes(), 2096);
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, fd_a).unwrap().size,
        1000
    );

    // chmod / fchmod & utimens / futimens.
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/tmp/a", 0o600)
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/tmp/a")
            .unwrap()
            .mode
            & 0o7777,
        0o600
    );
    env.vfs.fchmod(&env.thread, &env.fds, fd_b, 0o750).unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, fd_b).unwrap().mode & 0o7777,
        0o750
    );

    env.vfs
        .utimens(
            &env.thread,
            env.fs_ctx,
            b"/tmp/a",
            UtimeSpec::Set(123_456),
            UtimeSpec::Set(789_012),
            true,
        )
        .unwrap();
    let st_a = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/a").unwrap();
    assert_eq!(st_a.atime_ns, 123_456);
    assert_eq!(st_a.mtime_ns, 789_012);

    env.vfs
        .futimens(
            &env.thread,
            &env.fds,
            fd_a,
            UtimeSpec::Omit,
            UtimeSpec::Set(999_999),
        )
        .unwrap();
    let st_a2 = env.vfs.fstat(&env.thread, &env.fds, fd_a).unwrap();
    assert_eq!(st_a2.atime_ns, 123_456);
    assert_eq!(st_a2.mtime_ns, 999_999);

    // Open-but-unlinked file keeps both its bytes and inode accounted until closed!
    env.vfs.unlink(&env.thread, env.fs_ctx, b"/tmp/b").unwrap();
    assert_eq!(tmp.used_inodes(), 5);
    assert_eq!(tmp.used_bytes(), 2096);
    env.vfs.close(&env.thread, &env.fds, fd_b).unwrap();
    assert_eq!(tmp.used_inodes(), 4);
    assert_eq!(tmp.used_bytes(), 1000);
    assert!(tmp.stats().table_bytes > 0);

    // O_TRUNC releases truncated bytes from quota.
    let fd_a_trunc = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/tmp/a",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(tmp.used_bytes(), 0);
    env.vfs.close(&env.thread, &env.fds, fd_a_trunc).unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_a).unwrap();
}

#[test]
fn devfs_char_devices_symlinks_rule_h1_urandom_and_ptmx_end_to_end() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // /dev is mounted read-only (cannot create files inside /dev), yet character devices
    // remain openable with O_RDWR!
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/forbidden",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        ),
        Err(Errno::EROFS)
    );

    // /dev/null (1:3)
    let null_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/null",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let st_null = env.vfs.fstat(&env.thread, &env.fds, null_fd).unwrap();
    assert_eq!(st_null.mode & S_IFMT, S_IFCHR);
    assert_eq!(st_null.rdev, makedev(1, 3));
    let mut buf = [0xFFu8; 32];
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, null_fd, &mut buf)
            .unwrap(),
        0
    );
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, null_fd, b"discard me")
            .unwrap(),
        10
    );
    env.vfs.close(&env.thread, &env.fds, null_fd).unwrap();

    // /dev/zero (1:5)
    let zero_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/zero",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, zero_fd).unwrap().rdev,
        makedev(1, 5)
    );
    buf.fill(0xAA);
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, zero_fd, &mut buf)
            .unwrap(),
        32
    );
    assert!(buf.iter().all(|&b| b == 0));
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, zero_fd, b"ok")
            .unwrap(),
        2
    );
    env.vfs.close(&env.thread, &env.fds, zero_fd).unwrap();

    // /dev/full (1:7)
    let full_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/full",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, full_fd).unwrap().rdev,
        makedev(1, 7)
    );
    buf.fill(0xBB);
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, full_fd, &mut buf)
            .unwrap(),
        32
    );
    assert!(buf.iter().all(|&b| b == 0));
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, full_fd, b"no space"),
        Err(Errno::ENOSPC)
    );
    env.vfs.close(&env.thread, &env.fds, full_fd).unwrap();

    // /dev/urandom (1:9) & /dev/random (1:8) strictly via Rule-H1 `Host::fill_random`!
    let before_calls = test_host().fill_random_calls();
    for (path, expected_rdev) in [
        (&b"/dev/urandom"[..], makedev(1, 9)),
        (&b"/dev/random"[..], makedev(1, 8)),
    ] {
        let fd = env
            .vfs
            .open(&env.thread, env.fs_ctx, &env.fds, path, OpenFlags::RDWR, 0)
            .unwrap();
        assert_eq!(
            env.vfs.fstat(&env.thread, &env.fds, fd).unwrap().rdev,
            expected_rdev
        );
        let mut rbuf = [0u8; 32];
        assert_eq!(
            env.vfs.read(&env.thread, &env.fds, fd, &mut rbuf).unwrap(),
            32
        );
        assert!(rbuf.iter().any(|&b| b != 0));
        assert_eq!(
            env.vfs.write(&env.thread, &env.fds, fd, b"seed").unwrap(),
            4
        );
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
    assert!(test_host().fill_random_calls() >= before_calls + 2);

    // /dev/stdin, /dev/stdout, /dev/stderr symlinks -> /proc/self/fd/{0,1,2}.
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/dev/stdin")
            .unwrap(),
        b"/proc/self/fd/0"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/dev/stdout")
            .unwrap(),
        b"/proc/self/fd/1"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/dev/stderr")
            .unwrap(),
        b"/proc/self/fd/2"
    );

    // End-to-end interactive /dev/ptmx + /dev/pts/0 through Vfs!
    let ptmx = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let idx = env
        .vfs
        .ioctl(&env.thread, &env.fds, ptmx, TIOCGPTN, 0)
        .unwrap();
    assert_eq!(idx, 0);
    env.vfs
        .ioctl(&env.thread, &env.fds, ptmx, TIOCSPTLCK, 0)
        .unwrap();
    let pts_path = format!("/dev/pts/{idx}");
    let pts = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            pts_path.as_bytes(),
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Terminal sends "echo ok\r", shell reads "echo ok\n" and prints "ok\n",
    // terminal reads echoed "echo ok\r\n" + output "ok\r\n"!
    env.vfs
        .write(&env.thread, &env.fds, ptmx, b"echo ok\r")
        .unwrap();
    let mut cmd = [0u8; 32];
    let n = env.vfs.read(&env.thread, &env.fds, pts, &mut cmd).unwrap();
    assert_eq!(&cmd[..n], b"echo ok\n");

    env.vfs.write(&env.thread, &env.fds, pts, b"ok\n").unwrap();
    let mut screen = [0u8; 64];
    let sn = env
        .vfs
        .read(&env.thread, &env.fds, ptmx, &mut screen)
        .unwrap();
    assert_eq!(&screen[..sn], b"echo ok\r\nok\r\n");

    env.vfs.close(&env.thread, &env.fds, pts).unwrap();
    env.vfs.close(&env.thread, &env.fds, ptmx).unwrap();
}
