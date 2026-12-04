#![forbid(unsafe_code)]

//! Sticky-bit (`S_ISVTX`, `0o1777`) cross-directory `rename` and `RENAME_EXCHANGE` tests.

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{DacCred, OpenFlags, RENAME_EXCHANGE, RENAME_NOREPLACE, S_ISVTX};

use ipc_devfs_common::TestEnv;

const fn unprivileged(uid: u32) -> DacCred {
    DacCred {
        fsuid: uid,
        fsgid: uid,
        cap_dac_override: false,
        cap_dac_read_search: false,
        cap_fowner: false,
        cap_fsetid: false,
    }
}

#[test]
fn sticky_dir_blocks_non_owner_cross_dir_rename_and_exchange() {
    let env = TestEnv::new();

    // Create `/sticky` (owned by uid 0, mode 0o1777) and `/dest` (owned by uid 0, mode 0o777).
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sticky", 0o777)
        .unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/sticky", 0o1777)
        .unwrap();
    let sticky_st = env.vfs.stat(&env.thread, env.fs_ctx, b"/sticky").unwrap();
    assert_ne!(sticky_st.mode & S_ISVTX, 0);

    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dest", 0o777)
        .unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/dest", 0o777)
        .unwrap();

    // Create `/sticky/alice_file` owned by uid 1000 and `/dest/bob_file` owned by uid 2000.
    let fd_a = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sticky/alice_file",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_a).unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/sticky/alice_file",
            Some(1000),
            Some(1000),
            false,
        )
        .unwrap();

    let fd_b = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dest/bob_file",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_b).unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/dest/bob_file",
            Some(2000),
            Some(2000),
            false,
        )
        .unwrap();

    let alice_ino = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/sticky/alice_file")
        .unwrap()
        .ino;
    let bob_ino = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/dest/bob_file")
        .unwrap()
        .ino;

    let bob = unprivileged(2000);
    let alice = unprivileged(1000);

    // 1. Non-owner Bob cannot move Alice's file out of sticky `/sticky` into `/dest`.
    assert_eq!(
        env.vfs.rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice_file",
            None,
            b"/dest/stolen",
            0,
            bob,
        ),
        Err(Errno::EPERM)
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/sticky/alice_file")
            .unwrap()
            .ino,
        alice_ino
    );
    assert_eq!(
        env.vfs.stat(&env.thread, env.fs_ctx, b"/dest/stolen"),
        Err(Errno::ENOENT)
    );

    // 2. Non-owner Bob cannot RENAME_EXCHANGE Alice's file in `/sticky` with `/dest/bob_file`
    //    (in either direction).
    assert_eq!(
        env.vfs.rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice_file",
            None,
            b"/dest/bob_file",
            RENAME_EXCHANGE,
            bob,
        ),
        Err(Errno::EPERM)
    );
    assert_eq!(
        env.vfs.rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/dest/bob_file",
            None,
            b"/sticky/alice_file",
            RENAME_EXCHANGE,
            bob,
        ),
        Err(Errno::EPERM)
    );

    // 3. Non-owner Bob cannot overwrite Alice's file inside sticky `/sticky`.
    assert_eq!(
        env.vfs.rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/dest/bob_file",
            None,
            b"/sticky/alice_file",
            0,
            bob,
        ),
        Err(Errno::EPERM)
    );

    // Both source and destination directories must remain completely intact.
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/sticky/alice_file")
            .unwrap()
            .ino,
        alice_ino
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/dest/bob_file")
            .unwrap()
            .ino,
        bob_ino
    );

    // 4. Positive control: entry owner Alice CAN RENAME_EXCHANGE and rename her own file
    //    out of `/sticky`.
    env.vfs
        .rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice_file",
            None,
            b"/dest/bob_file",
            RENAME_EXCHANGE,
            alice,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/sticky/alice_file")
            .unwrap()
            .ino,
        bob_ino
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/dest/bob_file")
            .unwrap()
            .ino,
        alice_ino
    );

    // 5. Positive control: directory owner (uid 0, even without DAC_OVERRIDE) CAN rename
    //    any entry inside `/sticky`.
    env.vfs
        .rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice_file",
            None,
            b"/dest/reclaimed",
            0,
            DacCred::NO_DAC_CAPS,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/dest/reclaimed")
            .unwrap()
            .ino,
        bob_ino
    );
    assert_eq!(
        env.vfs.stat(&env.thread, env.fs_ctx, b"/sticky/alice_file"),
        Err(Errno::ENOENT)
    );
}

#[test]
fn sticky_dir_uses_cap_fowner_and_noreplace_returns_eexist() {
    let env = TestEnv::new();

    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sticky", 0o777)
        .unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/sticky", 0o1777)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dest", 0o777)
        .unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/dest", 0o777)
        .unwrap();

    let fd_a = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sticky/alice",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o666,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_a).unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/sticky/alice",
            Some(1000),
            Some(1000),
            false,
        )
        .unwrap();

    let fd_b = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dest/bob",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o666,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_b).unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/dest/bob",
            Some(2000),
            Some(2000),
            false,
        )
        .unwrap();

    let bob_dac_only = DacCred {
        cap_dac_override: true,
        ..unprivileged(2000)
    };
    let bob_fowner = DacCred {
        cap_fowner: true,
        ..unprivileged(2000)
    };

    // 1. RENAME_NOREPLACE against an existing entry in a sticky dir returns EEXIST (not EPERM).
    let err = env
        .vfs
        .rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/dest/bob",
            None,
            b"/sticky/alice",
            RENAME_NOREPLACE,
            unprivileged(2000),
        )
        .unwrap_err();
    assert_eq!(err, Errno::EEXIST);

    // 2. CAP_DAC_OVERRIDE alone (without CAP_FOWNER) does NOT bypass S_ISVTX.
    let err = env
        .vfs
        .rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice",
            None,
            b"/dest/stolen",
            0,
            bob_dac_only,
        )
        .unwrap_err();
    assert_eq!(err, Errno::EPERM);
    assert_eq!(
        env.vfs
            .unlink_with_cred(&env.thread, env.fs_ctx, b"/sticky/alice", bob_dac_only),
        Err(Errno::EPERM)
    );

    // 3. CAP_FOWNER (even without CAP_DAC_OVERRIDE) DOES override S_ISVTX on 0o1777.
    env.vfs
        .rename_at_with_cred(
            &env.thread,
            env.fs_ctx,
            None,
            b"/sticky/alice",
            None,
            b"/dest/moved_by_fowner",
            0,
            bob_fowner,
        )
        .unwrap();
    assert_eq!(
        env.vfs.stat(&env.thread, env.fs_ctx, b"/sticky/alice"),
        Err(Errno::ENOENT)
    );
    assert!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/dest/moved_by_fowner")
            .is_ok()
    );
}
