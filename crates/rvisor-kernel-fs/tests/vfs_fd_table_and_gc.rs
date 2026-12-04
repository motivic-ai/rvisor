#![forbid(unsafe_code)]

//! Package F1 `FdTable`, `FileDescription`, `SCM_RIGHTS` GC, and pin-accounting integration tests.

mod vfs_common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    ExternalPin, FD_CLOEXEC, FdTable, FileDescDropAction, FileDescSpec, FileKind, FileOpContext,
    FileOps, GcCandidateHook, GcKill, O_CLOEXEC, OpenFlags, PollEvents, PollPin, SeekFrom,
};
use rvisor_kernel_table::Handle;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use vfs_common::setup_vfs;

struct MockUnixSocketOps {
    released: AtomicUsize,
    flushed: AtomicUsize,
    ioctls: AtomicUsize,
}

impl MockUnixSocketOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: AtomicUsize::new(0),
            flushed: AtomicUsize::new(0),
            ioctls: AtomicUsize::new(0),
        })
    }
}

impl FileOps for MockUnixSocketOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let msg = format!("sock:{}", ctx.backend_id);
        let bytes = msg.as_bytes();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.ioctls.fetch_add(1, Ordering::AcqRel);
        Ok(ctx.backend_id + cmd + arg)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::OUT
    }

    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        self.flushed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn release(&self, _ctx: &FileOpContext<'_>) {
        self.released.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn fd_table_file_description_fork_cloexec_concurrency_and_scm_rights_gc() {
    let (domain, vfs, _root_mem, mut thread, ctx) = setup_vfs();

    // --- Basic FD allocation, dup/dup2/dup3, O_CLOEXEC, RLIMIT_NOFILE, sparse high FD ---
    let fds = FdTable::new(65_536);
    let fd0 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/f0.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(fd0, 0);
    let fd1 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/f1.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::CLOEXEC,
            0o644,
        )
        .unwrap();
    assert_eq!(fd1, 1);
    assert_eq!(fds.get_fd_flags(fd0).unwrap(), 0);
    assert_eq!(fds.get_fd_flags(fd1).unwrap(), FD_CLOEXEC);

    // dup2(fd1, fd1) is a no-op that PRESERVES FD_CLOEXEC!
    assert_eq!(vfs.dup2(&thread, &fds, fd1, fd1).unwrap(), fd1);
    assert_eq!(fds.get_fd_flags(fd1).unwrap(), FD_CLOEXEC);

    // dup3(fd1, fd1, 0) -> EINVAL; invalid flag -> EINVAL.
    assert_eq!(
        vfs.dup3(&thread, &fds, fd1, fd1, 0).unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        vfs.dup3(&thread, &fds, fd1, 2, 0xDEAD).unwrap_err(),
        Errno::EINVAL
    );

    // dup3 with O_CLOEXEC to a sparse high FD (50_000) via SparseRadixArray!
    let high_fd = vfs.dup3(&thread, &fds, fd0, 50_000, O_CLOEXEC).unwrap();
    assert_eq!(high_fd, 50_000);
    assert_eq!(fds.get_fd_flags(50_000).unwrap(), FD_CLOEXEC);
    // SparseRadixArray must allocate only touched chunks, NOT 50,000 slots!
    assert!(
        fds.allocated_bytes() < 64 * 1024,
        "sparse FD table allocated {} bytes (expected < 64 KiB)",
        fds.allocated_bytes()
    );

    // Write via fd0, seek/read via dup'd high_fd (shared FileDescription offset!).
    assert_eq!(vfs.write(&thread, &fds, fd0, b"shared-offset").unwrap(), 13);
    assert_eq!(
        vfs.lseek(&thread, &fds, high_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let mut rbuf = [0u8; 32];
    let n = vfs.read(&thread, &fds, high_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"shared-offset");

    // Fork clone_fd_table copies all open FDs including sparse high FD and CLOEXEC flags!
    let child_fds = vfs.clone_fd_table(&thread, &fds).unwrap();
    assert_eq!(child_fds.open_count(), fds.open_count());
    assert_eq!(child_fds.get_fd_flags(50_000).unwrap(), FD_CLOEXEC);

    // execve close_on_exec in child closes fd1 and 50_000, leaving fd0 intact!
    let closed_cnt = vfs.close_on_exec(&thread, &child_fds);
    assert_eq!(closed_cnt, 2);
    assert_eq!(child_fds.open_count(), 1);
    assert_eq!(
        vfs.read(&thread, &child_fds, 50_000, &mut rbuf)
            .unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.pread(&thread, &child_fds, fd0, 0, &mut rbuf).unwrap(),
        13
    );
    vfs.close_all_fds(&thread, &child_fds);

    // Open-but-unlinked file semantics: unlink while open -> still readable/writable -> close frees!
    vfs.unlink(&thread, ctx, b"/f0.txt").unwrap();
    assert_eq!(
        vfs.stat(&thread, ctx, b"/f0.txt").unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(vfs.pread(&thread, &fds, fd0, 0, &mut rbuf).unwrap(), 13);
    vfs.close(&thread, &fds, fd0).unwrap();
    vfs.close(&thread, &fds, 50_000).unwrap();
    vfs.close(&thread, &fds, fd1).unwrap();

    // RLIMIT_NOFILE ceiling enforcement (EMFILE).
    let tiny_fds = FdTable::new(3);
    for i in 0..3 {
        let p = format!("/lim_{i}");
        let fd = vfs
            .open(
                &thread,
                ctx,
                &tiny_fds,
                p.as_bytes(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();
        assert_eq!(fd, i);
    }
    assert_eq!(
        vfs.open(
            &thread,
            ctx,
            &tiny_fds,
            b"/lim_3",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap_err(),
        Errno::EMFILE
    );
    // Closing fd 1 frees lowest available slot -> next alloc_fd returns 1!
    vfs.close(&thread, &tiny_fds, 1).unwrap();
    let reused = vfs
        .open(
            &thread,
            ctx,
            &tiny_fds,
            b"/lim_3",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(reused, 1);
    vfs.close_all_fds(&thread, &tiny_fds);

    // --- Issue #13 cross-swath seam: custom FileKind::UNIX_SOCKET FileOps + SCM_RIGHTS GC pins ---
    let sock_ops = MockUnixSocketOps::new();
    vfs.register_file_ops(
        FileKind::UNIX_SOCKET,
        Arc::clone(&sock_ops) as Arc<dyn FileOps>,
    );

    let sock_fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 42, 0)
        .unwrap();
    let n = vfs.read(&thread, &fds, sock_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"sock:42");
    assert_eq!(vfs.ioctl(&thread, &fds, sock_fd, 10, 5).unwrap(), 57);
    assert_eq!(sock_ops.ioctls.load(Ordering::Acquire), 1);

    // Verify SCM_RIGHTS external_pins vs inflight_count (Hazard O:D11.4: blocked recvmsg survives GC!).
    let pinned_sock = fds.get_and_pin(&thread, vfs.file_table(), sock_fd).unwrap();
    let sock_h = pinned_sock.handle();
    {
        let pin = thread.pin();
        // Currently: 1 FD table ref + 1 blocker/syscall pin (`pinned_sock`) = 2 external, 0 inflight.
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 2);
        assert_eq!(c.inflight_count, 0);
        assert!(c.is_externally_rooted());
        assert!(!c.is_gc_candidate());

        // Queue into SCM_RIGHTS receive buffer (`inflight` 0 -> 1).
        assert!(vfs.file_table().add_inflight(&pin, sock_h));
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 2);
        assert_eq!(c.inflight_count, 1);
        assert!(!c.is_gc_candidate());
    }

    // Close the FD table entry while `pinned_sock` simulates a task blocked in `recvmsg`!
    vfs.close(&thread, &fds, sock_fd).unwrap();
    assert_eq!(sock_ops.flushed.load(Ordering::Acquire), 1);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 0); // MUST stay alive!

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 1); // blocker pin keeps it externally rooted!
        assert_eq!(c.inflight_count, 1);
        assert!(c.is_externally_rooted());
        assert!(!c.is_gc_candidate());
        // GC MUST refuse to kill it while blocked recvmsg holds external pin (Hazard O:D11.4)!
        assert_eq!(vfs.file_table().try_gc_kill(&pin, sock_h), GcKill::Refused);
    }

    // Now blocker exits `recvmsg` without taking the FD -> external_pins drops 1 -> 0 while inflight == 1!
    let action = {
        let pin = thread.pin();
        vfs.file_table().unpin_external(&pin, sock_h)
    };
    assert_eq!(action, FileDescDropAction::BecameGcCandidate);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 0);

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 0);
        assert_eq!(c.inflight_count, 1);
        assert!(!c.is_externally_rooted());
        assert!(c.is_gc_candidate());

        // Test atomic `transfer_inflight_to_external` -> rescues back to external root!
        assert!(vfs.file_table().transfer_inflight_to_external(&pin, sock_h));
        let c2 = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c2.external_pins, 1);
        assert_eq!(c2.inflight_count, 0);

        // Put back in flight and drop external pin so GC can sweep an unreachable cycle!
        assert!(vfs.file_table().add_inflight(&pin, sock_h));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, sock_h),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(
            vfs.file_table().try_gc_kill(&pin, sock_h),
            GcKill::ReleaseNow
        );
        // Once killed by GC, no speculative pin may land!
        assert!(!vfs.file_table().try_pin_external(&pin, sock_h));
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), sock_h);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 1);

    // --- Concurrent lock-free `get_and_pin` vs `close` & `dup2` stress ---
    let shared_fds = FdTable::with_default_limit();
    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(7));
    let mut joins = Vec::new();

    for tid in 0..4usize {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let sf = Arc::clone(&shared_fds);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut hits = 0usize;
            while !s.load(Ordering::Relaxed) {
                let fd = (tid % 2) as u32;
                if let Ok(pf) = sf.get_and_pin(&rt, v.file_table(), fd) {
                    let mut tmp = [0u8; 16];
                    let _ =
                        v.with_pinned_file_ops(&rt, pf.handle(), |ops, c| ops.read(c, &mut tmp));
                    v.unpin_file(&rt, pf);
                    hits += 1;
                }
                if (hits & 63) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            hits
        }));
    }

    for tid in 0..2usize {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let sf = Arc::clone(&shared_fds);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut n = 0usize;
            while !s.load(Ordering::Relaxed) {
                if let Ok(f) =
                    v.create_anon_file(&rt, FileKind::UNIX_SOCKET, OpenFlags::RDWR, tid as u64, 0)
                {
                    if let Ok(Some(old)) = sf.install_at(tid as u32, f.handle(), false) {
                        let _ = v.file_table().unpin_and_release(
                            &rt,
                            v.mounts(),
                            v.ops_registry(),
                            old,
                        );
                    }
                    let _ = v.close(&rt, &sf, tid as u32);
                }
                n += 1;
                if (n & 31) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            n
        }));
    }

    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(150));
    });
    stop.store(true, Ordering::Relaxed);
    for j in joins {
        let _ = j.join().unwrap();
    }
    vfs.close_all_fds(&thread, &shared_fds);
    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn audit_2_file_desc_gc_kill_and_remove_inflight_releases_exactly_once() {
    let (_domain, vfs, root_mem, thread, ctx) = setup_vfs();
    let root_fs = root_mem.filesystem();

    // Register a custom tracking FileOps so we can verify `FileOps::release` count
    // alongside real `(mount, dentry)` pin counts!
    let custom_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 1);
    let tracking_ops = MockUnixSocketOps::new();
    vfs.register_file_ops(custom_kind, Arc::clone(&tracking_ops) as Arc<dyn FileOps>);

    // Create a backing file so our FileDescription owns a real (mount, dentry) pin!
    let (file_dentry, file_inode) = root_mem
        .create_file_with_bytes(&thread, root_fs.root_dentry(), b"gc_target", 0o644, b"x")
        .unwrap();
    let root_mount = vfs.mounts().root_mount();

    // Helper: allocate a FileDescription pinned to (root_mount, file_dentry).
    let alloc_backed = || {
        let pp = vfs
            .mounts()
            .pin_path(
                &thread,
                rvisor_kernel_fs::PathHandle {
                    mount: root_mount,
                    dentry: file_dentry,
                    inode: file_inode,
                },
            )
            .unwrap();
        vfs.file_table()
            .alloc(
                &thread,
                FileDescSpec {
                    kind: custom_kind,
                    flags: OpenFlags::RDWR,
                    mount: pp.mount,
                    dentry: pp.dentry,
                    inode: pp.inode,
                    backend_id: 77,
                    backend_aux: 0,
                },
            )
            .unwrap()
    };

    // Case A: `try_gc_kill` claims teardown BEFORE `remove_inflight` drains inflight 2 -> 1 -> 0.
    // `remove_inflight` MUST NOT return `ReleaseNow` a second time, and `finish_release` /
    // `FileOps::release` / `unpin_dentry` MUST run EXACTLY ONCE!
    let mnt_pins_before = vfs.mounts().mount_pin_count(&thread, root_mount).unwrap();
    let h1 = alloc_backed();
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(1));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before + 1)
    );

    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h1));
        assert!(vfs.file_table().add_inflight(&pin, h1));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h1),
            FileDescDropAction::BecameGcCandidate
        );
        // GC claims ownership of teardown by setting FILE_DESC_DEAD_BIT (0 -> 1).
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h1), GcKill::ReleaseNow);
        // Second GC kill attempt must fail.
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h1), GcKill::Refused);
        // Draining both inflight refs while FILE_DESC_DEAD_BIT is already set MUST return Alive!
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h1),
            FileDescDropAction::Alive
        );
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h1),
            FileDescDropAction::Alive
        );
        let counts = vfs.file_table().pin_counts(&pin, h1).unwrap();
        assert!(counts.dead);
        assert_eq!(counts.external_pins, 0);
        assert_eq!(counts.inflight_count, 0);
    }

    // Only the GC winner runs `finish_release` -> runs EXACTLY ONCE!
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h1);
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 1);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before)
    );

    // Case B: `try_gc_kill` -> `finish_release` BEFORE `remove_inflight` -> still releases ONCE!
    let h2 = alloc_backed();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h2));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h2),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h2), GcKill::ReleaseNow);
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h2);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h2),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 2);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));

    // Case C: Non-GC teardown via `remove_inflight` still returns `ReleaseNow` cleanly once!
    let h3 = alloc_backed();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h3));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h3),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h3),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h3);
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 3);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before)
    );

    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn try_pin_external_nonzero_fails_at_zero_external_pins_while_try_pin_external_succeeds() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);

    {
        let pin = thread.pin();
        // While externally rooted (`ext == 1`), `try_pin_external_nonzero` succeeds (`1 -> 2`).
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Pinned
        );
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count), (2, 0));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::Alive
        );

        // Place in flight (`inflight: 0 -> 1`) and drop the last external pin (`1 -> 0`).
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));

        // With `external_pins == 0` and `inflight_count == 1`, `try_pin_external_nonzero` MUST fail.
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
        let c_after = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!(c_after.external_pins, 0);

        // `try_pin_external` still succeeds from zero (needed by MSG_PEEK / epoll / restore).
        assert!(vfs.file_table().try_pin_external(&pin, h));
        let c_pinned = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c_pinned.external_pins, c_pinned.inflight_count), (1, 1));

        // Once back at `external_pins == 1`, `try_pin_external_nonzero` succeeds again.
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Pinned
        );
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::Alive
        );
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::BecameGcCandidate
        );

        // Drop the remaining in-flight ref -> dead; both pin methods must fail.
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
        assert!(!vfs.file_table().try_pin_external(&pin, h));
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    vfs.unpin_fs_context(&thread, ctx);
}

/// At the maximum external pin count every increment refuses and changes nothing:
/// lookups and `dup` answer `EMFILE`, and a table clone rolls back what it had pinned.
#[test]
fn external_pin_count_refuses_at_its_maximum() {
    const MAX: u32 = (1 << 31) - 1;
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let anon = |id| {
        vfs.create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, id, 0)
            .unwrap()
    };
    let (other_fd, fd, spare_fd) = (anon(1), anon(2), anon(3));
    let handle = |fd| {
        let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
        let h = pinned.handle();
        vfs.unpin_file(&thread, pinned);
        h
    };
    let (other, h, spare) = (handle(other_fd), handle(fd), handle(spare_fd));
    let external = |h| {
        let pin = thread.pin();
        vfs.file_table().pin_counts(&pin, h).unwrap().external_pins
    };

    {
        let pin = thread.pin();
        let files = vfs.file_table();
        files.set_external_pins_for_test(&pin, h, MAX - 1);
        assert_eq!(files.try_pin_external_nonzero(&pin, h), ExternalPin::Pinned);
        assert_eq!(files.try_pin_external_nonzero(&pin, h), ExternalPin::Full);
        assert!(!files.try_pin_external(&pin, h));
        assert!(files.add_inflight(&pin, h));
        assert!(!files.transfer_inflight_to_external(&pin, h));
        assert_eq!(files.remove_inflight(&pin, h), FileDescDropAction::Alive);
    }
    assert_eq!(external(h), MAX);

    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EMFILE)
    );
    assert_eq!(vfs.dup(&thread, &fds, fd), Err(Errno::EMFILE));
    assert_eq!(vfs.dup2(&thread, &fds, fd, spare_fd), Err(Errno::EMFILE));
    assert_eq!(vfs.dup3(&thread, &fds, fd, spare_fd, 0), Err(Errno::EMFILE));
    assert_eq!(handle(spare_fd), spare, "dup2 left its target in place");
    assert_eq!(
        fds.clone_table(&thread, vfs.file_table()).err(),
        Some(Errno::EMFILE)
    );
    assert_eq!((external(other), external(h), external(spare)), (1, MAX, 1));

    {
        let pin = thread.pin();
        vfs.file_table().set_external_pins_for_test(&pin, h, 1);
    }
    let child = fds.clone_table(&thread, vfs.file_table()).unwrap();
    assert_eq!((external(other), external(h), external(spare)), (2, 2, 2));
    vfs.close_all_fds(&thread, &child);
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn get_and_pin_refuses_a_slot_whose_description_has_no_external_pin() {
    // The state a lookup sees when it read the slot before a concurrent `close` removed the
    // descriptor and dropped its pin, with the description still in flight: the slot value
    // names a live description that only a queue holds. Taking a pin from zero here would
    // hand a descriptor-table reference to something a collection may already be emptying.
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);

    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
        // Drop the descriptor's pin and leave the slot naming `h`.
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::BecameGcCandidate
        );
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));
    }

    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EBADF)
    );
    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));
    }

    // The same lookup while an `epoll` readiness check holds its pin on the description
    // (the third task of the interleaving): the poll pin is not an external pin, so the
    // lookup is refused all the same and nothing is pinned.
    {
        let pin = thread.pin();
        assert_eq!(vfs.file_table().try_pin_poll(&pin, h), PollPin::Pinned);
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
    }
    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EBADF)
    );
    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!(
            (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
            (0, 1, 1, false)
        );
        assert_eq!(
            vfs.file_table().unpin_poll(&pin, h),
            FileDescDropAction::Alive
        );
    }

    assert_eq!(fds.remove_fd(fd), Ok(h));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    vfs.unpin_fs_context(&thread, ctx);
}

struct CountingCandidateHook(AtomicUsize);

impl GcCandidateHook for CountingCandidateHook {
    fn on_gc_candidate(
        &self,
        _thread: &rvisor_kernel_table::RegisteredThread,
        _file: Handle<rvisor_kernel_core::kind::FileDescription>,
    ) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn poll_pins_are_counted_apart_and_the_description_is_released_exactly_once() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 7);
    let ops = MockUnixSocketOps::new();
    vfs.register_file_ops(kind, Arc::clone(&ops) as Arc<dyn FileOps>);
    let hook = Arc::new(CountingCandidateHook(AtomicUsize::new(0)));
    vfs.file_table()
        .register_gc_candidate_hook(Arc::clone(&hook) as Arc<dyn GcCandidateHook>);
    let fds = FdTable::with_default_limit();
    let baseline = vfs.file_table().stats().live_rows;
    let released = || ops.released.load(Ordering::Acquire);
    let open = || {
        let fd = vfs
            .create_anon_fd(&thread, &fds, kind, OpenFlags::RDWR, 7, 0)
            .unwrap();
        let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
        let h = pinned.handle();
        vfs.unpin_file(&thread, pinned);
        (fd, h)
    };
    let counts = |h| {
        let pin = thread.pin();
        vfs.file_table()
            .pin_counts(&pin, h)
            .map(|c| (c.external_pins, c.inflight_count, c.poll_pins, c.dead))
    };
    let pin_poll = |h| {
        let pin = thread.pin();
        vfs.file_table().try_pin_poll(&pin, h)
    };

    // A. A poll pin beside a descriptor: dropping it changes nothing else.
    let (fd, h) = open();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(counts(h), Some((1, 0, 1, false)));
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(counts(h), Some((1, 0, 0, false)));
    assert_eq!(released(), 0);

    // B. The poll pin is the last reference: `close` does not release under the poller and
    // no later readiness check can pin, so the poll unpin releases, once.
    assert_eq!(pin_poll(h), PollPin::Pinned);
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(counts(h), Some((0, 0, 1, true)));
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(released(), 0);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
    }
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 1);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // C. In flight only and polled: the poll unpin reports no candidate and fires no hook;
    // the last in-flight reference releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(hook.0.load(Ordering::Acquire), 1);
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(counts(h), Some((0, 1, 1, false)));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().unpin_poll(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(pin_poll(h), PollPin::Pinned);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(hook.0.load(Ordering::Acquire), 1);
    assert_eq!(counts(h), Some((0, 1, 0, false)));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    assert_eq!(released(), 2);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // D. In flight only, polled, and the last in-flight reference goes first: the poll
    // unpin releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(counts(h), Some((0, 0, 1, true)));
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(released(), 2);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 3);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // E. A kill while two readiness checks hold poll pins: the kill succeeds, nothing is
    // released under a poller, no new poll pin lands, and the last poll unpin releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(pin_poll(h), PollPin::Pinned);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().try_gc_kill(&pin, h),
            GcKill::ReleaseAtLastPollUnpin
        );
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h), GcKill::Refused);
        assert!(!vfs.file_table().try_pin_external(&pin, h));
        assert!(!vfs.file_table().add_inflight(&pin, h));
    }
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(counts(h), Some((0, 1, 2, true)));
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 3);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(released(), 3);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 4);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);
    assert_eq!(hook.0.load(Ordering::Acquire), 3);

    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn poll_pin_and_inflight_fields_refuse_at_their_maximum_without_touching_the_others() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);
    let files = vfs.file_table();
    let pin = thread.pin();

    const POLL_MAX: u32 = (1 << 12) - 1;
    const INFLIGHT_MAX: u32 = (1 << 20) - 1;

    for _ in 0..POLL_MAX {
        assert_eq!(files.try_pin_poll(&pin, h), PollPin::Pinned);
    }
    assert_eq!(files.try_pin_poll(&pin, h), PollPin::Full);
    for _ in 0..INFLIGHT_MAX {
        assert!(files.add_inflight(&pin, h));
    }
    assert!(!files.add_inflight(&pin, h));
    let c = files.pin_counts(&pin, h).unwrap();
    assert_eq!(
        (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
        (1, INFLIGHT_MAX, POLL_MAX, false)
    );

    // One poll pin dropped: the next readiness check gets its pin.
    assert_eq!(files.unpin_poll(&pin, h), FileDescDropAction::Alive);
    assert_eq!(files.try_pin_poll(&pin, h), PollPin::Pinned);
    assert!(files.transfer_inflight_to_external(&pin, h));
    assert!(files.add_inflight(&pin, h));
    assert_eq!(files.unpin_external(&pin, h), FileDescDropAction::Alive);

    for _ in 0..POLL_MAX {
        assert_eq!(files.unpin_poll(&pin, h), FileDescDropAction::Alive);
    }
    for _ in 0..INFLIGHT_MAX {
        assert_eq!(files.remove_inflight(&pin, h), FileDescDropAction::Alive);
    }
    let c = files.pin_counts(&pin, h).unwrap();
    assert_eq!(
        (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
        (1, 0, 0, false)
    );
    vfs.close(&thread, &fds, fd).unwrap();
    vfs.unpin_fs_context(&thread, ctx);
}
