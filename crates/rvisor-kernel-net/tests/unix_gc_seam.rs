#![forbid(unsafe_code)]

//! End-to-end integration tests for the `AF_UNIX` `SCM_RIGHTS` cycle collector
//! wired through the `rvisor-kernel-net` <-> `rvisor-kernel-fs` VFS seam (issue #1881).
//!
//! Covers every correctness case, every `FileDescDropAction::BecameGcCandidate`
//! trigger path, the cheap no-op filter, the explicit snapshot-path call, and
//! deterministic concurrency gates.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::kind::{FileDescription, FsContext};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, host, init_host};
use rvisor_kernel_fs::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLLIN, EpollEvent, EpollWaitOutcome, FdTable,
    FileDescDropAction, MemFs, MountFlags, OpenFlags, PinnedFile, PollEvents, PollFd, PollOutcome,
    ReadinessListener, Vfs,
};
use rvisor_kernel_net::abi::{
    AF_UNIX, DeferredActions, Errno, MsgFlags, PeerCredentials, SOCK_DGRAM, SOCK_STREAM, net_errno,
};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::sockabi::{LinuxSockAddr, SOCK_CLOEXEC};
use rvisor_kernel_net::unix::types::{RecvControlLimit, UnixAddr};
use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{ClockId, Deadline, TaskHandleSet};

// ---------------------------------------------------------------------------
// 100% safe `#![forbid(unsafe_code)]` Rule-H1 TestHost & TestSandbox
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(13);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let _ = init_host(HOST.get_or_init(SafeTestHost::new));
}

struct TestSandbox {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    net: Arc<NetSubsystem>,
    fds: Arc<FdTable>,
    fs_ctx: Handle<FsContext>,
    thread: RegisteredThread,
}

impl TestSandbox {
    fn new(id: u64) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(SandboxId::new(1, id));
        net.register_with_vfs(&vfs);
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            net,
            fds,
            fs_ctx,
            thread,
        }
    }

    fn creds() -> PeerCredentials {
        PeerCredentials {
            pid: 1000,
            uid: 1000,
            gid: 1000,
        }
    }

    fn open_pipe(&self) -> (u32, u32) {
        self.vfs
            .create_pipe(&self.thread, &self.fds, OpenFlags::NONBLOCK.bits())
            .unwrap()
    }

    fn open_regular_file(&self, path: &[u8]) -> u32 {
        self.vfs
            .open(
                &self.thread,
                self.fs_ctx,
                &self.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o600,
            )
            .unwrap()
    }

    fn open_eventfd(&self) -> u32 {
        self.vfs
            .create_eventfd(&self.thread, &self.fds, 1, OpenFlags::NONBLOCK.bits())
            .unwrap()
    }

    fn file_handle(&self, fd: u32) -> Handle<FileDescription> {
        let p = self
            .fds
            .get_and_pin(&self.thread, self.vfs.file_table(), fd)
            .unwrap();
        let h = p.handle();
        self.vfs.unpin_file(&self.thread, p);
        h
    }

    fn assert_pipe_eof(&self, pr: u32) {
        let mut buf = [0u8; 8];
        let n = self.vfs.read(&self.thread, &self.fds, pr, &mut buf);
        assert_eq!(n, Ok(0), "expected pipe read end to observe EOF (Ok(0))");
    }

    fn assert_pipe_still_open(&self, pr: u32) {
        let mut buf = [0u8; 8];
        let r = self.vfs.read(&self.thread, &self.fds, pr, &mut buf);
        assert_eq!(
            r,
            Err(Errno::EAGAIN),
            "expected non-blocking pipe write end to still be alive (EAGAIN)"
        );
    }

    fn assert_abstract_rebindable(&self, name: &[u8]) {
        let probe = self
            .net
            .socket(
                &self.vfs,
                &self.thread,
                &self.fds,
                AF_UNIX as i32,
                SOCK_DGRAM,
                0,
            )
            .unwrap();
        self.net
            .bind(
                &self.vfs,
                &self.thread,
                &self.fds,
                probe,
                &LinuxSockAddr::Unix(UnixAddr::Abstract(name.to_vec())),
            )
            .expect("abstract socket name must be released and rebindable after collection");
        self.vfs.close(&self.thread, &self.fds, probe).unwrap();
    }

    fn send_rights(
        &self,
        fd_table: &FdTable,
        sock_fd: u32,
        dest: Option<&LinuxSockAddr>,
        payload: &[u8],
        rights_fds: &[i32],
    ) {
        let ctrl = SendMsgControl {
            rights_fds: rights_fds.to_vec(),
            ..Default::default()
        };
        let n = self
            .net
            .sendmsg(
                &self.vfs,
                &self.thread,
                fd_table,
                sock_fd,
                payload,
                dest,
                &ctrl,
                MsgFlags::EMPTY,
                Self::creds(),
            )
            .unwrap();
        assert_eq!(n, payload.len());
    }
}

struct CountingListener {
    wakes: AtomicUsize,
    saw_nonzero_locks: AtomicBool,
}

impl CountingListener {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wakes: AtomicUsize::new(0),
            saw_nonzero_locks: AtomicBool::new(false),
        })
    }
}

impl ReadinessListener for CountingListener {
    fn on_ready(&self, _events: PollEvents) {
        if held_lock_count() != 0 {
            self.saw_nonzero_locks.store(true, Ordering::SeqCst);
        }
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

// ===========================================================================
// 1. Two-socket cycle with all descriptors closed (abstract DGRAM, STREAM
//    socketpair, and pathname socket), plus non-socket descriptions (pipe,
//    regular file, eventfd)
// ===========================================================================

#[test]
fn two_socket_cycle_all_closed_collects_endpoints_names_and_foreign_descs() {
    let sb = TestSandbox::new(1);

    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_two_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_two_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();

    // Non-socket descriptions queued inside the cycle: pipe, regular file, eventfd.
    let (pr, pw) = sb.open_pipe();
    let reg = sb.open_regular_file(b"/cycle_reg.txt");
    let efd = sb.open_eventfd();
    let reg_h = sb.file_handle(reg);
    let efd_h = sb.file_handle(efd);

    // Queue `a` + pipe write end + regular file into `b`; queue `b` + eventfd into `a`.
    sb.send_rights(
        &sb.fds,
        a,
        Some(&addr_b),
        b"ab",
        &[a as i32, pw as i32, reg as i32],
    );
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32, efd as i32]);

    // Drop external references to foreign descriptions; they remain alive only in flight.
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, reg).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, efd).unwrap();
    sb.assert_pipe_still_open(pr);

    // Close `a` first: `b` still holds an external FD so the cycle must stay alive.
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);

    // Close `b`: automatic trigger collects the cycle immediately!
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"gc_two_a");
    sb.assert_abstract_rebindable(b"gc_two_b");
    sb.assert_pipe_eof(pr);
    {
        let pin = sb.thread.pin();
        assert!(
            sb.vfs.file_table().pin_counts(&pin, reg_h).is_none(),
            "queued regular file FileDescription must be released"
        );
        assert!(
            sb.vfs.file_table().pin_counts(&pin, efd_h).is_none(),
            "queued eventfd FileDescription must be released"
        );
    }
    let counters = sb.net.unix_gc_counters();
    assert!(counters.collections_run >= 1);
    assert_eq!(counters.endpoints_collected, 2);

    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
}

#[test]
fn two_socket_stream_socketpair_and_pathname_cycle_collects_and_releases_path() {
    let sb = TestSandbox::new(2);

    // Connected stream socketpair cycle: s0 holds s1 + pipe, s1 holds s0.
    let (s0, s1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let (pr, pw) = sb.open_pipe();
    sb.send_rights(&sb.fds, s0, None, b"0->1", &[s0 as i32, pw as i32]);
    sb.send_rights(&sb.fds, s1, None, b"1->0", &[s1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // Pathname-bound SOCK_DGRAM cycle: verify `path_ns` binding is removed on collection
    // so after unlinking the VFS socket node the same pathname can be bound again.
    let p1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let p2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let path1 = LinuxSockAddr::Unix(UnixAddr::Pathname(b"/gc_path_1.sock".to_vec()));
    let path2 = LinuxSockAddr::Unix(UnixAddr::Pathname(b"/gc_path_2.sock".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, p1, &path1)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, p2, &path2)
        .unwrap();

    let (pr2, pw2) = sb.open_pipe();
    sb.send_rights(&sb.fds, p1, Some(&path2), b"1", &[p1 as i32, pw2 as i32]);
    sb.send_rights(&sb.fds, p2, Some(&path1), b"2", &[p2 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, p1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, p2).unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();

    // Unlink the filesystem socket nodes and rebind the same pathnames.
    sb.vfs
        .unlink(&sb.thread, sb.fs_ctx, b"/gc_path_1.sock")
        .unwrap();
    sb.vfs
        .unlink(&sb.thread, sb.fs_ctx, b"/gc_path_2.sock")
        .unwrap();
    let rebind = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, rebind, &path1)
        .expect("pathname socket must be rebindable after collection and unlink");
    sb.vfs.close(&sb.thread, &sb.fds, rebind).unwrap();
}

// ===========================================================================
// 2. Cycle with one socket still open (same FdTable via `dup`, and another
//    process's FdTable via `fork` / `clone_fd_table`)
// ===========================================================================

#[test]
fn cycle_rooted_by_dup_or_fork_is_not_collected_and_recvmsg_works() {
    let sb = TestSandbox::new(3);

    // --- Part A: same FdTable via `dup` ---
    let (s0, s1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let s1_dup = sb.vfs.dup(&sb.thread, &sb.fds, s1).unwrap();
    let (pr, pw) = sb.open_pipe();

    sb.send_rights(&sb.fds, s0, None, b"to1", &[s0 as i32, pw as i32]);
    sb.send_rights(&sb.fds, s1, None, b"to0", &[s1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

    // `s1_dup` keeps the entire cycle alive.
    assert_eq!(sb.net.unix().live_count(), 2);
    let stats = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats.collected, 0);
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);

    // Receive `s0` + `pw` via `s1_dup`, verify both work!
    let mut buf = [0u8; 16];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1_dup,
            &mut buf,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"to1");
    assert_eq!(out.rights_fds.len(), 2);
    let recv_s0 = out.rights_fds[0] as u32;
    let recv_pw = out.rights_fds[1] as u32;
    sb.vfs.write(&sb.thread, &sb.fds, recv_pw, b"ok").unwrap();
    let mut pbuf = [0u8; 4];
    assert_eq!(sb.vfs.read(&sb.thread, &sb.fds, pr, &mut pbuf), Ok(2));
    assert_eq!(&pbuf[..2], b"ok");

    // Receive `s1` back from `recv_s0` and verify round-trip traffic.
    let out0 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            recv_s0,
            &mut buf,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..out0.bytes], b"to0");
    assert_eq!(out0.rights_fds.len(), 1);
    let recv_s1 = out0.rights_fds[0] as u32;
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            recv_s1,
            b"ping",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let (n, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            recv_s0,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n], b"ping");

    // Clean up Part A.
    for fd in [s1_dup, recv_s0, recv_s1, recv_pw, pr] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
    assert_eq!(sb.net.unix().live_count(), 0);

    // --- Part B: another process's FdTable via `fork` (`clone_fd_table`) ---
    let (c0, c1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let child_fds = sb.vfs.clone_fd_table(&sb.thread, &sb.fds).unwrap();
    // Child closes `c0`, keeping only `c1`.
    sb.vfs.close(&sb.thread, &child_fds, c0).unwrap();

    sb.send_rights(&sb.fds, c0, None, b"f1", &[c0 as i32]);
    sb.send_rights(&sb.fds, c1, None, b"f0", &[c1 as i32]);

    // Parent closes BOTH `c0` and `c1`! Child still holds `c1`.
    sb.vfs.close(&sb.thread, &sb.fds, c0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, c1).unwrap();
    assert_eq!(sb.net.unix().live_count(), 2);

    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &child_fds,
            c1,
            &mut buf,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"f1");
    assert_eq!(out.rights_fds.len(), 1);
    let child_recv_c0 = out.rights_fds[0] as u32;
    // Re-queue `child_recv_c0` back into `c1`, then close child's entire table -> collected!
    sb.send_rights(
        &child_fds,
        child_recv_c0,
        None,
        b"again",
        &[child_recv_c0 as i32],
    );
    sb.vfs.close_all_fds(&sb.thread, &child_fds);
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 3. Cycle with zero FDs open but pinned by a blocked task (`poll`,
//    syscall `PinnedFile` as in blocking `recvmsg`/`accept`), plus `epoll`
// ===========================================================================

#[test]
fn cycle_pinned_by_blocked_poll_or_syscall_pin_is_not_collected_until_unblocked() {
    let sb = TestSandbox::new(4);

    // --- Part A: real blocking `vfs.poll_fds` on a background thread ---
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_poll_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_poll_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();

    // Put `b` in `a`'s queue and `a` in `b`'s queue.
    // Wait: `poll(POLLIN)` on `b` would return immediately if `b` already has a datagram!
    // Use `POLLOUT`? No, dgram is writable. Use `POLLPRI` (never ready on AF_UNIX) so
    // `vfs.poll_fds` truly blocks in `WaitQueue` holding its `PinnedFile` on `b`!
    let (pr, pw) = sb.open_pipe();
    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

    let tasks = Arc::clone(sb.vfs.tasks());
    let poll_task = tasks
        .spawn_init_process(&sb.thread, TaskHandleSet::default())
        .unwrap();
    let vfs_bg = Arc::clone(&sb.vfs);
    let fds_bg = Arc::clone(&sb.fds);
    let b_h = sb.file_handle(b);
    let entered = Arc::new(AtomicBool::new(false));
    let entered_bg = Arc::clone(&entered);

    let bg = thread::spawn(move || {
        let mut bg_thread = vfs_bg.quiescence().register();
        let mut entries = [PollFd {
            fd: b as i32,
            events: PollEvents::PRI.bits() as u16,
            revents: 0,
        }];
        entered_bg.store(true, Ordering::Release);
        let deadline = Deadline::new(
            ClockId::Monotonic,
            host().monotonic_nanos().saturating_add(250_000_000),
        ); // 250ms
        vfs_bg.poll_fds(
            &fds_bg,
            &mut entries,
            Some(deadline),
            &poll_task.owner,
            &mut bg_thread,
        )
    });

    // Wait until `poll_fds` has pinned `b` (`external_pins` rises from 1 to 2).
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let pin = sb.thread.pin();
        if sb
            .vfs
            .file_table()
            .pin_counts(&pin, b_h)
            .is_some_and(|p| p.external_pins >= 2)
        {
            break;
        }
        thread::yield_now();
    }
    assert!(entered.load(Ordering::Acquire));
    {
        let pin = sb.thread.pin();
        assert_eq!(
            sb.vfs
                .file_table()
                .pin_counts(&pin, b_h)
                .unwrap()
                .external_pins,
            2,
            "poll_fds must hold a PinnedFile external pin while blocked"
        );
    }

    // Close BOTH FDs in `fd_table` while `poll_fds` is still blocked on `b`!
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    // Zero FDs open anywhere, yet `b` is pinned by the blocked `poll_fds` -> MUST survive!
    assert_eq!(sb.net.unix().live_count(), 2);
    let stats = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats.collected, 0);
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);

    // Wait for `poll_fds` to time out and drop its `PinnedFile` -> triggers automatic collection!
    let poll_res = bg.join().unwrap().unwrap();
    assert_eq!(poll_res, PollOutcome::TimedOut);

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"gc_poll_a");
    sb.assert_abstract_rebindable(b"gc_poll_b");
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // --- Part B: direct syscall `PinnedFile` (the pin held across blocking recvmsg/accept) ---
    let (s0, s1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let (pr2, pw2) = sb.open_pipe();
    sb.send_rights(&sb.fds, s0, None, b"x", &[s0 as i32, pw2 as i32]);
    sb.send_rights(&sb.fds, s1, None, b"y", &[s1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();

    // Syscall pins `s0` before blocking, then another thread closes both FDs.
    let syscall_pin = sb
        .fds
        .get_and_pin(&sb.thread, sb.vfs.file_table(), s0)
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

    // Still pinned by the in-progress syscall: nothing collected!
    assert_eq!(sb.net.unix().live_count(), 2);
    let stats2 = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats2.collected, 0);
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr2);

    // Releasing the syscall pin hits `BecameGcCandidate` and collects immediately!
    sb.vfs.unpin_file(&sb.thread, syscall_pin);
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();
}

#[test]
fn cycle_watched_by_epoll_is_collected_and_epoll_watch_auto_removed() {
    // On Linux (and in `rvisor-kernel-fs`), `epoll` does NOT hold an external pin on
    // watched files: closing all FDs of an unreachable cycle allows GC to reclaim it, and
    // `FileDescriptionTable::finish_release` invokes `EpollRegistry::on_file_release` to
    // automatically remove the dead watch without panicking or leaking.
    let sb = TestSandbox::new(5);
    let tasks = Arc::clone(sb.vfs.tasks());
    let main_task = tasks
        .spawn_init_process(&sb.thread, TaskHandleSet::default())
        .unwrap();
    let mut main_thread = sb.vfs.quiescence().register();

    let epfd = sb
        .vfs
        .epoll_create1(&main_thread, &sb.fds, EPOLL_CLOEXEC)
        .unwrap();

    let (s0, s1) = sb
        .net
        .socketpair(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            s0,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0x50,
            }),
        )
        .unwrap();

    sb.send_rights(&sb.fds, s0, None, b"x", &[s0 as i32, pw as i32]);
    sb.send_rights(&sb.fds, s1, None, b"y", &[s1 as i32]);
    sb.vfs.close(&main_thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, s0).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, s1).unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr);

    let mut events = [EpollEvent { events: 0, data: 0 }; 4];
    let wait = sb
        .vfs
        .epoll_wait(
            &sb.fds,
            epfd,
            &mut events,
            Some(Deadline::new(ClockId::Monotonic, host().monotonic_nanos())),
            &main_task.owner,
            &mut main_thread,
        )
        .unwrap();
    assert_eq!(wait, EpollWaitOutcome::TimedOut);

    sb.vfs.close(&main_thread, &sb.fds, epfd).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, pr).unwrap();
}

// ===========================================================================
// 4. Non-cyclic chain (A queued in B, B open; then B closed -> ordinary
//    reference counting releases A without needing GC collection)
// ===========================================================================

#[test]
fn non_cyclic_chain_releases_by_ordinary_refcounting_without_gc_collection() {
    let sb = TestSandbox::new(6);

    // Case A: empty socket `a` queued in `b` -> closing `a` doesn't even trigger a GC scan!
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"chain_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"chain_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();

    sb.send_rights(&sb.fds, a, Some(&addr_b), b"a_in_b", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();

    // `b` is still open: nothing collected, and `a` had no outgoing edges so 0 GC runs!
    assert_eq!(sb.net.unix().live_count(), 2);
    assert_eq!(sb.net.unix_gc_counters().collections_run, 0);

    // Close `b`: ordinary refcounting releases `b` -> `remove_inflight(a)` -> `ReleaseNow`!
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().collections_run, 0);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
    sb.assert_abstract_rebindable(b"chain_a");
    sb.assert_abstract_rebindable(b"chain_b");

    // Case B: 3-step chain `pipe -> c -> d` where `c` DOES hold an outgoing right (`pipe`).
    let c = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let d = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"chain_c".to_vec()));
    let addr_d = LinuxSockAddr::Unix(UnixAddr::Abstract(b"chain_d".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, c, &addr_c)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, d, &addr_d)
        .unwrap();

    let (pr, pw) = sb.open_pipe();
    sb.send_rights(&sb.fds, d, Some(&addr_c), b"p_in_c", &[pw as i32]);
    sb.send_rights(&sb.fds, c, Some(&addr_d), b"c_in_d", &[c as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, c).unwrap();

    // `d` is open so `c` and `pipe` survive.
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);

    // Closing `d` drops `d` -> cascades `c` -> cascades `pw`, all via ordinary refcounting!
    sb.vfs.close(&sb.thread, &sb.fds, d).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
    sb.assert_pipe_eof(pr);
    sb.assert_abstract_rebindable(b"chain_c");
    sb.assert_abstract_rebindable(b"chain_d");
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
}

// ===========================================================================
// 5. Socket queued in the recv_queue of an unaccepted connection sitting in
//    a listener's accept_queue (listener closed, listener in embryo's queue,
//    and 2-hop cycle listener -> embryo -> A -> listener)
// ===========================================================================

#[test]
fn unaccepted_embryo_in_accept_queue_refcount_and_cycles() {
    let sb = TestSandbox::new(7);

    // --- Part A: listener closed (not in flight) cascades through embryo ---
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let srv_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_embryo_a".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv, &srv_addr)
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 8).unwrap();

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();

    let extra = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let (pr, pw) = sb.open_pipe();
    // Client sends `extra` and `pw` into the unaccepted embryo's recv_queue!
    sb.send_rights(&sb.fds, cli, None, b"emb", &[extra as i32, pw as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, extra).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    // Live endpoints: srv + embryo + cli + extra = 4.
    assert_eq!(sb.net.unix().live_count(), 4);

    // Close listener without ever calling `accept` -> cascades embryo -> releases extra & pw.
    sb.vfs.close(&sb.thread, &sb.fds, srv).unwrap();
    assert_eq!(sb.net.unix().live_count(), 1); // only `cli` remains
    sb.assert_abstract_rebindable(b"gc_embryo_a");
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, cli).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);

    // --- Part B: listener itself queued inside its own embryo's recv_queue! ---
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let srv_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_embryo_self".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv, &srv_addr)
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 8).unwrap();

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();

    let (pr, pw) = sb.open_pipe();
    // Queue the listener FD itself + pipe into the unaccepted embryo's recv_queue!
    sb.send_rights(&sb.fds, cli, None, b"self_l", &[srv as i32, pw as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3); // srv + embryo + cli

    // Close listener FD: listener <-> embryo cycle is unreachable even though `cli` is open!
    sb.vfs.close(&sb.thread, &sb.fds, srv).unwrap();

    assert_eq!(sb.net.unix().live_count(), 1); // only `cli` remains
    sb.assert_abstract_rebindable(b"gc_embryo_self");
    sb.assert_pipe_eof(pr);

    // Pending client sees reset / EPIPE on next write.
    let err = sb.net.sendto(
        &sb.vfs,
        &sb.thread,
        &sb.fds,
        cli,
        b"after",
        MsgFlags::NOSIGNAL,
        None,
    );
    assert_eq!(err, Err(Errno::EPIPE));
    sb.vfs.close(&sb.thread, &sb.fds, cli).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);

    // --- Part C: 2-hop cycle: listener -> embryo -> dgram A -> listener ---
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let srv_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_embryo_hop".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv, &srv_addr)
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 8).unwrap();

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();

    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let a_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_embryo_a2".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &a_addr)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    // Put `a` + `pw` into embryo's recv_queue; put `srv` into `a`'s recv_queue.
    sb.send_rights(&sb.fds, cli, None, b"e->a", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, a, Some(&a_addr), b"a->l", &[srv as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    assert_eq!(sb.net.unix().live_count(), 4); // srv + embryo + cli + a

    // Close `srv` first: `a` is still open, so nothing collected.
    sb.vfs.close(&sb.thread, &sb.fds, srv).unwrap();
    assert_eq!(sb.net.unix().live_count(), 4);
    sb.assert_pipe_still_open(pr);

    // Close `a`: entire cycle (srv + embryo + a) is collected!
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    assert_eq!(sb.net.unix().live_count(), 1); // only `cli`
    sb.assert_abstract_rebindable(b"gc_embryo_hop");
    sb.assert_abstract_rebindable(b"gc_embryo_a2");
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, cli).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 6. Three-socket ring AND self-loop
// ===========================================================================

#[test]
fn three_socket_ring_and_self_loop_collected() {
    let sb = TestSandbox::new(8);

    // --- Three-socket ring: s1 -> s2 -> s3 -> s1 ---
    let mut socks = Vec::new();
    let mut addrs = Vec::new();
    for i in 0..3 {
        let s = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let name = format!("gc_ring_{i}").into_bytes();
        let addr = LinuxSockAddr::Unix(UnixAddr::Abstract(name));
        sb.net.bind(&sb.vfs, &sb.thread, &sb.fds, s, &addr).unwrap();
        socks.push(s);
        addrs.push(addr);
    }
    let (pr, pw) = sb.open_pipe();

    sb.send_rights(
        &sb.fds,
        socks[0],
        Some(&addrs[1]),
        b"1",
        &[socks[0] as i32, pw as i32],
    );
    sb.send_rights(&sb.fds, socks[1], Some(&addrs[2]), b"2", &[socks[1] as i32]);
    sb.send_rights(&sb.fds, socks[2], Some(&addrs[0]), b"3", &[socks[2] as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

    sb.vfs.close(&sb.thread, &sb.fds, socks[0]).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, socks[1]).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3);
    sb.assert_pipe_still_open(pr);

    sb.vfs.close(&sb.thread, &sb.fds, socks[2]).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    for i in 0..3 {
        sb.assert_abstract_rebindable(format!("gc_ring_{i}").as_bytes());
    }
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // --- Self-loop: socket sent over itself ---
    let s = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let self_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_self_loop".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, s, &self_addr)
        .unwrap();
    let (pr2, pw2) = sb.open_pipe();
    sb.send_rights(&sb.fds, s, Some(&self_addr), b"me", &[s as i32, pw2 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s).unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"gc_self_loop");
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 4);
}

// ===========================================================================
// 7. Description in flight twice in the same queue, AND in two different
//    queues (including Event #2: dropping an external in-flight edge via
//    close or MSG_CTRUNC collects an already-closed cycle)
// ===========================================================================

#[test]
fn inflight_twice_in_same_queue_and_in_two_different_queues() {
    let sb = TestSandbox::new(9);

    // --- Part A: same queue twice (s0 sent twice + pw sent twice into s1; s1 into s0) ---
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_dup_q_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_dup_q_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    sb.send_rights(&sb.fds, a, Some(&addr_b), b"m1", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_b), b"m2", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"m3", &[b as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"gc_dup_q_a");
    sb.assert_abstract_rebindable(b"gc_dup_q_b");
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // --- Part B: in two different queues (cycle `a <-> b` + external open `carrier`) ---
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let carrier = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_twoq_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_twoq_b".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_twoq_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr2, pw2) = sb.open_pipe();

    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw2 as i32]);
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
    // Also place `a` in `carrier`'s queue (a second queue!).
    sb.send_rights(&sb.fds, a, Some(&addr_c), b"ac", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();

    // Close both `a` and `b`: `carrier` keeps `a` (and transitively `b` and `pw2`) alive!
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3);
    sb.assert_pipe_still_open(pr2);

    // Close `carrier` (which is NOT in flight -> ReleaseNow): its deferred `remove_inflight(a)`
    // sees `a` remain `is_gc_candidate()` and triggers GC automatically!
    sb.vfs.close(&sb.thread, &sb.fds, carrier).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"gc_twoq_a");
    sb.assert_abstract_rebindable(b"gc_twoq_b");
    sb.assert_abstract_rebindable(b"gc_twoq_c");
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();

    // --- Part C: Event #2 via `recvmsg(..., max_rights = 0)` (`MSG_CTRUNC`) ---
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let carrier = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_ctrunc_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_ctrunc_b".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_ctrunc_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr3, pw3) = sb.open_pipe();

    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw3 as i32]);
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_c), b"ac", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw3).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3);

    // Truncate `carrier`'s queued right (`max_rights = 0`) while `carrier` stays open!
    let mut buf = [0u8; 8];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            carrier,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert!(out.flags.contains(MsgFlags::CTRUNC));
    assert!(out.rights_fds.is_empty());

    // `a` and `b` must be collected immediately even though `carrier` is still open!
    assert_eq!(sb.net.unix().live_count(), 1);
    sb.assert_abstract_rebindable(b"gc_ctrunc_a");
    sb.assert_abstract_rebindable(b"gc_ctrunc_b");
    sb.assert_pipe_eof(pr3);
    sb.vfs.close(&sb.thread, &sb.fds, carrier).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr3).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 8. `SCM_RIGHTS` with `MSG_PEEK` and partly consumed `SOCK_STREAM` message
// ===========================================================================

#[test]
fn scm_rights_msg_peek_and_partial_stream_read_keep_counts_exact() {
    let sb = TestSandbox::new(10);

    // --- Part A: MSG_PEEK ---
    let (s0, s1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let (pr, pw) = sb.open_pipe();
    let s0_h = sb.file_handle(s0);
    let pw_h = sb.file_handle(pw);

    sb.send_rights(&sb.fds, s0, None, b"peekme", &[s0 as i32, pw as i32]);
    sb.send_rights(&sb.fds, s1, None, b"back", &[s1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();

    // Before peek: s0 has ext=0, inflight=1; pw has ext=0, inflight=1.
    {
        let pin = sb.thread.pin();
        let ps0 = sb.vfs.file_table().pin_counts(&pin, s0_h).unwrap();
        let ppw = sb.vfs.file_table().pin_counts(&pin, pw_h).unwrap();
        assert_eq!((ps0.external_pins, ps0.inflight_count), (0, 1));
        assert_eq!((ppw.external_pins, ppw.inflight_count), (0, 1));
    }

    // Peek via `s1`: installs new FDs (`ext += 1`), leaves `inflight` untouched (`== 1`).
    let mut buf = [0u8; 16];
    let peeked = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            &mut buf,
            MsgFlags::PEEK,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..peeked.bytes], b"peekme");
    assert_eq!(peeked.rights_fds.len(), 2);
    let peek_s0 = peeked.rights_fds[0] as u32;
    let peek_pw = peeked.rights_fds[1] as u32;
    {
        let pin = sb.thread.pin();
        let ps0 = sb.vfs.file_table().pin_counts(&pin, s0_h).unwrap();
        let ppw = sb.vfs.file_table().pin_counts(&pin, pw_h).unwrap();
        assert_eq!((ps0.external_pins, ps0.inflight_count), (1, 1));
        assert_eq!((ppw.external_pins, ppw.inflight_count), (1, 1));
    }

    // Close `s1` and `peek_pw`: `peek_s0` still roots the cycle!
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, peek_pw).unwrap();
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);

    // Close `peek_s0`: now everything is unreachable and collected cleanly!
    sb.vfs.close(&sb.thread, &sb.fds, peek_s0).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr);
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // --- Part B: partly consumed SOCK_STREAM message with SCM_RIGHTS ---
    let (st0, st1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let (pr2, pw2) = sb.open_pipe();
    let st0_h = sb.file_handle(st0);
    let pw2_h = sb.file_handle(pw2);

    sb.send_rights(&sb.fds, st0, None, b"abcdefgh", &[st0 as i32, pw2 as i32]);
    sb.send_rights(&sb.fds, st1, None, b"back", &[st1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, st0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();

    // First read consumes only 4 of 8 bytes; rights are drained once on the first read.
    let mut half = [0u8; 4];
    let r1 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            st1,
            &mut half,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&half[..r1.bytes], b"abcd");
    assert_eq!(r1.rights_fds.len(), 2);
    let got_st0 = r1.rights_fds[0] as u32;
    let got_pw2 = r1.rights_fds[1] as u32;
    {
        let pin = sb.thread.pin();
        let pst0 = sb.vfs.file_table().pin_counts(&pin, st0_h).unwrap();
        let ppw2 = sb.vfs.file_table().pin_counts(&pin, pw2_h).unwrap();
        assert_eq!((pst0.external_pins, pst0.inflight_count), (1, 0));
        assert_eq!((ppw2.external_pins, ppw2.inflight_count), (1, 0));
    }

    // Second read consumes remaining 4 bytes with zero rights (no double-transfer or underflow).
    let r2 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            st1,
            &mut half,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&half[..r2.bytes], b"efgh");
    assert!(r2.rights_fds.is_empty());

    // Close all FDs (`st1` is still in `got_st0`'s queue -> ordinary refcount cascade releases it).
    sb.vfs.close(&sb.thread, &sb.fds, got_pw2).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, st1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, got_st0).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();
}

// ===========================================================================
// 9. Every `BecameGcCandidate` trigger path: `close_all_fds`, `dup2`, `dup3`,
//    `close_on_exec` (`close` and `unpin_file` are covered above)
// ===========================================================================

#[test]
fn all_became_gc_candidate_paths_trigger_collection() {
    let sb = TestSandbox::new(11);

    let make_cycle_in = |fds: &FdTable, tag: &str, cloexec: bool| -> (u32, u32, u32) {
        let flags = if cloexec { SOCK_CLOEXEC } else { 0 };
        let a = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                fds,
                AF_UNIX as i32,
                SOCK_DGRAM | flags,
                0,
            )
            .unwrap();
        let b = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                fds,
                AF_UNIX as i32,
                SOCK_DGRAM | flags,
                0,
            )
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(format!("{tag}_a").into_bytes()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(format!("{tag}_b").into_bytes()));
        sb.net.bind(&sb.vfs, &sb.thread, fds, a, &addr_a).unwrap();
        sb.net.bind(&sb.vfs, &sb.thread, fds, b, &addr_b).unwrap();
        let (pr, pw) = sb
            .vfs
            .create_pipe(&sb.thread, fds, OpenFlags::NONBLOCK.bits())
            .unwrap();
        sb.send_rights(fds, a, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
        sb.send_rights(fds, b, Some(&addr_a), b"ba", &[b as i32]);
        sb.vfs.close(&sb.thread, fds, pw).unwrap();
        (a, b, pr)
    };

    // --- Path 1: `Vfs::close_all_fds` (process exit) ---
    {
        let proc_fds = FdTable::with_default_limit();
        let (_a, _b, _pr_local) = make_cycle_in(&proc_fds, "path_exit", false);
        let (pr_obs, pw_obs) = sb.open_pipe();
        let helper = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"path_exit_a".to_vec()));
        sb.send_rights(&sb.fds, helper, Some(&addr_a), b"p", &[pw_obs as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, helper).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, pw_obs).unwrap();
        assert_eq!(sb.net.unix().live_count(), 2);

        sb.vfs.close_all_fds(&sb.thread, &proc_fds);
        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"path_exit_a");
        sb.assert_abstract_rebindable(b"path_exit_b");
        sb.assert_pipe_eof(pr_obs);
        sb.vfs.close(&sb.thread, &sb.fds, pr_obs).unwrap();
    }

    // --- Path 2: `Vfs::dup2` overwriting the last FD of a cycle ---
    {
        let (a, b, pr) = make_cycle_in(&sb.fds, "path_dup2", false);
        let dummy = sb.open_regular_file(b"/dup2_dummy");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        assert_eq!(sb.net.unix().live_count(), 2);

        // Overwrite `b` using `dup2(dummy, b)` -> closes `b` -> collects cycle!
        sb.vfs.dup2(&sb.thread, &sb.fds, dummy, b).unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"path_dup2_a");
        sb.assert_abstract_rebindable(b"path_dup2_b");
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, dummy).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }

    // --- Path 3: `Vfs::dup3` overwriting the last FD of a cycle ---
    {
        let (a, b, pr) = make_cycle_in(&sb.fds, "path_dup3", false);
        let dummy = sb.open_regular_file(b"/dup3_dummy");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        assert_eq!(sb.net.unix().live_count(), 2);

        sb.vfs
            .dup3(&sb.thread, &sb.fds, dummy, b, OpenFlags::CLOEXEC.bits())
            .unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"path_dup3_a");
        sb.assert_abstract_rebindable(b"path_dup3_b");
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, dummy).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }

    // --- Path 4: `Vfs::close_on_exec` closing the last `SOCK_CLOEXEC` FDs of a cycle ---
    {
        let (a, b, pr) = make_cycle_in(&sb.fds, "path_cloexec", true);
        let _ = (a, b);
        assert_eq!(sb.net.unix().live_count(), 2);

        let closed = sb.vfs.close_on_exec(&sb.thread, &sb.fds);
        assert_eq!(closed, 2);
        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"path_cloexec_a");
        sb.assert_abstract_rebindable(b"path_cloexec_b");
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }
}

// ===========================================================================
// 10. Trigger filter no-op test: closing normal FDs, in-flight non-Unix FDs,
//     or in-flight empty/data-only Unix sockets does NOT run a collection
// ===========================================================================

#[test]
fn trigger_filter_skips_collection_when_no_cycle_possible() {
    let sb = TestSandbox::new(12);

    // 1. Open and close ordinary sockets, regular files, pipes, eventfds (nothing in flight).
    let s = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let f = sb.open_regular_file(b"/noop_reg");
    let (pr, pw) = sb.open_pipe();
    let efd = sb.open_eventfd();
    for fd in [s, f, pr, pw, efd] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
    assert_eq!(sb.net.unix_gc_counters().collections_run, 0);

    // 2. Pass a pipe, regular file, and a data-only Unix socket (no queued rights) in flight
    //    into an open receiver, then close all three passed FDs (`BecameGcCandidate` fires!).
    let (recv_s, send_s) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let data_only = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_do = LinuxSockAddr::Unix(UnixAddr::Abstract(b"data_only_sock".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, data_only, &addr_do)
        .unwrap();
    // Queue plain data (no SCM_RIGHTS) into `data_only`: still out-degree 0!
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            data_only,
            b"just_bytes",
            MsgFlags::EMPTY,
            Some(&addr_do),
        )
        .unwrap();

    let (pr2, pw2) = sb.open_pipe();
    let reg2 = sb.open_regular_file(b"/noop_inflight");
    sb.send_rights(
        &sb.fds,
        send_s,
        None,
        b"pass",
        &[pw2 as i32, reg2 as i32, data_only as i32],
    );

    // Closing `pw2`, `reg2`, and `data_only` all trigger `BecameGcCandidate`, yet NONE
    // can form a cycle (`pw2`/`reg2` are non-Unix; `data_only` has 0 outgoing GC edges).
    sb.vfs.close(&sb.thread, &sb.fds, pw2).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, reg2).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, data_only).unwrap();
    assert_eq!(
        sb.net.unix_gc_counters().collections_run,
        0,
        "collections_run must remain 0 when no candidate has outgoing GC edges"
    );

    // Closing receiver drops all passed FDs by ordinary refcounting, still 0 collections!
    sb.vfs.close(&sb.thread, &sb.fds, recv_s).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, send_s).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().collections_run, 0);
    sb.assert_pipe_eof(pr2);
    sb.vfs.close(&sb.thread, &sb.fds, pr2).unwrap();
}

// ===========================================================================
// 11. Explicit snapshot-path call: `NetSubsystem::collect_unix_garbage`
// ===========================================================================

#[test]
fn explicit_snapshot_collect_unix_garbage_collects_and_runs_deferred_before_returning() {
    let sb = TestSandbox::new(13);

    // Build a cycle (`a <-> b`) where `a` is ALSO connected to an external open stream peer
    // `watcher` so we can verify that `collect_unix_garbage` delivers deferred peer wakes
    // AND deferred foreign FD releases synchronously before returning!
    let (a, watcher) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_snap_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();

    // Register a `ReadinessListener` on `watcher` to observe deferred peer-close wakeup.
    let listener = CountingListener::new();
    let listener_dyn: Arc<dyn ReadinessListener> = Arc::clone(&listener) as _;
    let w_token = sb
        .vfs
        .register_waiter(&sb.thread, &sb.fds, watcher, listener_dyn)
        .unwrap();

    let (pr, pw) = sb.open_pipe();

    // Queue `a` + `pw` into `b` (via `b` sending to `addr_b`), and queue `b` into `a` (via `watcher`).
    sb.send_rights(&sb.fds, b, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, watcher, None, b"ba", &[b as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

    // Hold a temporary pin on `b` while closing both FDs, then drop the pin directly via
    // `unpin_external` (bypassing the automatic hook) so an uncollected cycle sits ready
    // for the explicit snapshot call.
    let pin_b = sb
        .fds
        .get_and_pin(&sb.thread, sb.vfs.file_table(), b)
        .unwrap();
    let fh_b = pin_b.handle();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3);
    {
        let pin = sb.thread.pin();
        let action = sb.vfs.file_table().unpin_external(&pin, fh_b);
        assert_eq!(action, FileDescDropAction::BecameGcCandidate);
    }
    let wakes_before = listener.wakes.load(Ordering::SeqCst);
    let runs_before = sb.net.unix_gc_counters().collections_run;

    // Now invoke the public snapshot-path method!
    let stats = sb.net.collect_unix_garbage(&sb.thread);

    assert_eq!(stats.candidates, 2);
    assert_eq!(stats.rescued, 0);
    assert_eq!(stats.collected, 2);
    assert_eq!(stats.dropped_messages, 2);
    assert_eq!(stats.released_foreign_fds, 1);
    assert_eq!(sb.net.unix().live_count(), 1); // only `watcher`
    assert_eq!(sb.net.unix_gc_counters().collections_run, runs_before + 1);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 2);

    // Deferred releases AND deferred wakes must already have executed before return!
    sb.assert_abstract_rebindable(b"gc_snap_b");
    sb.assert_pipe_eof(pr);
    assert!(
        listener.wakes.load(Ordering::SeqCst) > wakes_before,
        "watcher must have received its deferred peer-close wakeup before collect_unix_garbage returned"
    );
    assert!(
        !listener.saw_nonzero_locks.load(Ordering::SeqCst),
        "ReadinessListener must execute with held_lock_count() == 0"
    );

    let _ = sb
        .vfs
        .unregister_waiter(&sb.thread, &sb.fds, watcher, w_token);
    sb.vfs.close(&sb.thread, &sb.fds, watcher).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 12. Deterministic concurrency gates & multi-threaded race tests
// ===========================================================================

#[test]
fn gate_gc_races_sendmsg_recvmsg_close_and_transient_pin() {
    let sb = TestSandbox::new(14);

    // --- Gate A: GC racing `sendmsg` adding a right to a candidate's queue ---
    // GC holds `gc_lock.write()` at a barrier inside `pin_counts` while another thread
    // attempts `sendmsg` targeting the candidate; `sendmsg` blocks on `gc_lock.read()`,
    // sees the target was collected (`ECONNREFUSED`), and rolls back the right's
    // `inflight_count` cleanly so the right is released with zero leaks or underflows!
    {
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let b = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let sender = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_send_a".to_vec()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_send_b".to_vec()));
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
            .unwrap();

        let (pr, pw) = sb.open_pipe();
        sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32]);
        sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);

        // Leave `a <-> b` uncollected by bypassing the hook on `b`.
        let pin_b = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), b)
            .unwrap();
        let fh_b = pin_b.handle();
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        {
            let pin = sb.thread.pin();
            assert_eq!(
                sb.vfs.file_table().unpin_external(&pin, fh_b),
                FileDescDropAction::BecameGcCandidate
            );
        }

        let gate_in = Arc::new(Barrier::new(2));
        let gate_in_t = Arc::clone(&gate_in);
        let net_t = Arc::clone(&sb.net);
        let vfs_t = Arc::clone(&sb.vfs);
        let fds_t = Arc::clone(&sb.fds);
        let addr_a_t = addr_a.clone();

        let sender_thread = thread::spawn(move || {
            let t = vfs_t.quiescence().register();
            gate_in_t.wait();
            // Runs right after GC has entered `gc_lock.write()`.
            let ctrl = SendMsgControl {
                rights_fds: vec![pw as i32],
                ..Default::default()
            };
            net_t.sendmsg(
                &vfs_t,
                &t,
                &fds_t,
                sender,
                b"late",
                Some(&addr_a_t),
                &ctrl,
                MsgFlags::EMPTY,
                TestSandbox::creds(),
            )
        });

        let fired = AtomicBool::new(false);
        let mut deferred = DeferredActions::new();
        let (stats, killed) = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                if !fired.swap(true, Ordering::SeqCst) {
                    gate_in.wait();
                    // Give `sender_thread` time to resolve FDs, add_inflight, and park on `gc_lock.read()`.
                    thread::sleep(Duration::from_millis(25));
                }
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead))
            },
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs.file_table().try_gc_kill(&pin, fh)
            },
            &mut deferred,
        );
        for (idx, generation) in killed {
            let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
            sb.vfs.file_table().finish_release(
                &sb.thread,
                sb.vfs.mounts(),
                sb.vfs.ops_registry(),
                fh,
            );
        }
        // Let the sender thread finish its error rollback.
        let send_res = sender_thread.join().unwrap();
        assert_eq!(send_res, Err(net_errno::ECONNREFUSED));
        assert_eq!(stats.collected, 2);

        // `pw`'s inflight_count must have been rolled back to 0 so closing `pw` yields EOF!
        sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, sender).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
    }

    // --- Gate B: GC running in the mid-`recvmsg` window (after `unix.recvmsg` popped a
    //     right from the queue, before `transfer_inflight_to_external` executes) ---
    {
        let (s0, s1) = sb
            .net
            .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let s0_h = sb.file_handle(s0);
        sb.send_rights(&sb.fds, s0, None, b"mid", &[s0 as i32]);
        sb.send_rights(&sb.fds, s1, None, b"back", &[s1 as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();

        // Simulate the exact mid-`recvmsg` window: pop `s0` from `s1.recv_queue` via
        // `UnixTable::recvmsg`, close `s1`'s FD (still keeping `s1` alive? Even better:
        // keep `s1` open OR close `s1` while `s0` is in transit on the stack!).
        let s1_pin = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), s1)
            .unwrap();
        let s1_ep = {
            let pin = sb.thread.pin();
            let meta = sb
                .vfs
                .file_table()
                .meta_lockfree(&pin, s1_pin.handle())
                .unwrap();
            rvisor_kernel_net::abi::EndpointId::new(
                (meta.backend_id & 0xFFFF_FFFF) as u32,
                (meta.backend_id >> 32) as u32,
            )
        };
        let mut buf = [0u8; 8];
        let mut deferred = DeferredActions::new();
        let popped = sb
            .net
            .unix()
            .recvmsg(
                s1_ep,
                &mut buf,
                MsgFlags::EMPTY,
                RecvControlLimit { max_rights: 4 },
                &mut deferred,
            )
            .unwrap();
        assert_eq!(popped.rights.len(), 1);
        assert_eq!(popped.rights[0].index, s0_h.index);
        assert_eq!(popped.rights[0].generation, s0_h.generation);

        // Close `s1`'s FD now (only `s1_pin` remains, matching `NetSubsystem::recvmsg`'s `_guard`).
        sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

        // Run GC right in the middle of the `recvmsg` window: `s0` has `ext=0, inflight=1`,
        // is NOT in any queue, so `remaining_inflight[s0] == 1 > 0` -> MUST BE RESCUED!
        let stats = sb.net.collect_unix_garbage(&sb.thread);
        assert_eq!(stats.collected, 0);
        assert_eq!(stats.rescued, 1);
        assert_eq!(sb.net.unix().live_count(), 2);

        // Now complete `transfer_inflight_to_external` and install `s0` into `fd_table`!
        let transferred = {
            let pin = sb.thread.pin();
            sb.vfs
                .file_table()
                .transfer_inflight_to_external(&pin, s0_h)
        };
        assert!(transferred, "rescued in-transit FD must transfer cleanly");
        let new_s0 = sb.fds.alloc_fd(s0_h, false).unwrap();
        sb.vfs.unpin_file(&sb.thread, s1_pin);

        // `new_s0` still receives `s1` back and works!
        let out = sb
            .net
            .recvmsg(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                new_s0,
                &mut buf,
                MsgFlags::EMPTY,
                4,
            )
            .unwrap();
        assert_eq!(&buf[..out.bytes], b"back");
        assert_eq!(out.rights_fds.len(), 1);
        sb.vfs
            .close(&sb.thread, &sb.fds, out.rights_fds[0] as u32)
            .unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, new_s0).unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
    }

    // --- Gate C: transient external pin (simulating `epoll` readiness poll) appears
    //     between Phase 1 and Phase 4a -> `try_gc_kill` refuses -> dropping the transient
    //     pin via `vfs.unpin_file` immediately triggers GC and collects cleanly! ---
    {
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let b = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_ep_a".to_vec()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_ep_b".to_vec()));
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
            .unwrap();
        let (pr, pw) = sb.open_pipe();

        let fh_a = sb.file_handle(a);
        sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
        sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

        let pin_b = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), b)
            .unwrap();
        let fh_b = pin_b.handle();
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        {
            let pin = sb.thread.pin();
            assert_eq!(
                sb.vfs.file_table().unpin_external(&pin, fh_b),
                FileDescDropAction::BecameGcCandidate
            );
        }

        // Inside `try_gc_kill`, acquire a transient external pin on `fh_a` right before
        // `try_gc_kill` executes on it — simulating a concurrent `epoll` readiness poll!
        let pinned_a = AtomicBool::new(false);
        let mut deferred = DeferredActions::new();
        let (stats, killed) = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead))
            },
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                if fh == fh_a && !pinned_a.swap(true, Ordering::SeqCst) {
                    assert!(sb.vfs.file_table().try_pin_external(&pin, fh_a));
                }
                sb.vfs.file_table().try_gc_kill(&pin, fh)
            },
            &mut deferred,
        );
        // `fh_a` refused `try_gc_kill` (`rescued == 1`), `fh_b` was killed (`collected == 1`).
        assert_eq!(stats.rescued, 1);
        assert_eq!(stats.collected, 1);
        assert_eq!(killed, vec![(fh_b.index, fh_b.generation)]);

        // Run `finish_release` for `fh_b` and release deferred FDs (which decrements `fh_a`
        // and `pw`!).
        sb.vfs.file_table().finish_release(
            &sb.thread,
            sb.vfs.mounts(),
            sb.vfs.ops_registry(),
            fh_b,
        );
        for fd in deferred.released_fds {
            let fh = Handle::<FileDescription>::from_raw_parts(fd.index, fd.generation);
            let act = {
                let pin = sb.thread.pin();
                sb.vfs.file_table().remove_inflight(&pin, fh)
            };
            if act == FileDescDropAction::ReleaseNow {
                sb.vfs.file_table().finish_release(
                    &sb.thread,
                    sb.vfs.mounts(),
                    sb.vfs.ops_registry(),
                    fh,
                );
            }
        }
        // `fh_a` is still alive only because of the transient pin!
        assert_eq!(sb.net.unix().live_count(), 1);
        sb.assert_pipe_eof(pr);

        // Now `epoll` finishes and calls `vfs.unpin_file(fh_a)` -> `ReleaseNow` -> frees `fh_a`!
        sb.vfs.unpin_file(&sb.thread, PinnedFile(fh_a));
        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"gate_ep_a");
        sb.assert_abstract_rebindable(b"gate_ep_b");
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }

    // --- Gate D: GC racing a concurrent `close` on another thread ---
    // GC holds `gc_lock.write()` at a barrier inside `pin_counts` while thread 2 closes the
    // last FD of a second cycle (`c <-> d`). Thread 2's `unpin_external` succeeds lock-free,
    // then `has_outgoing_gc_edges` / `collect_garbage_vfs` waits on `gc_lock` until GC drops
    // it; both cycles (`a <-> b` and `c <-> d`) are reclaimed cleanly with zero deadlocks.
    {
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let b = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let c = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let d = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_cls_a".to_vec()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_cls_b".to_vec()));
        let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_cls_c".to_vec()));
        let addr_d = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_cls_d".to_vec()));
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, c, &addr_c)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, d, &addr_d)
            .unwrap();

        let (pr, pw) = sb.open_pipe();
        sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32]);
        sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
        sb.send_rights(&sb.fds, c, Some(&addr_d), b"cd", &[c as i32, pw as i32]);
        sb.send_rights(&sb.fds, d, Some(&addr_c), b"dc", &[d as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

        // Leave `a <-> b` uncollected; close `c` (leaving `d` open for thread 2 to close).
        let pin_b = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), b)
            .unwrap();
        let fh_b = pin_b.handle();
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, c).unwrap();
        {
            let pin = sb.thread.pin();
            assert_eq!(
                sb.vfs.file_table().unpin_external(&pin, fh_b),
                FileDescDropAction::BecameGcCandidate
            );
        }

        let gate = Arc::new(Barrier::new(2));
        let gate_t = Arc::clone(&gate);
        let vfs_t = Arc::clone(&sb.vfs);
        let fds_t = Arc::clone(&sb.fds);
        let closer = thread::spawn(move || {
            let t = vfs_t.quiescence().register();
            gate_t.wait();
            vfs_t.close(&t, &fds_t, d).unwrap();
        });

        let fired = AtomicBool::new(false);
        let mut deferred = DeferredActions::new();
        let (_stats, killed) = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                if !fired.swap(true, Ordering::SeqCst) {
                    gate.wait();
                    thread::sleep(Duration::from_millis(25));
                }
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead))
            },
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs.file_table().try_gc_kill(&pin, fh)
            },
            &mut deferred,
        );
        for (idx, generation) in killed {
            let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
            sb.vfs.file_table().finish_release(
                &sb.thread,
                sb.vfs.mounts(),
                sb.vfs.ops_registry(),
                fh,
            );
        }
        for fd in deferred.released_fds {
            let fh = Handle::<FileDescription>::from_raw_parts(fd.index, fd.generation);
            let act = {
                let pin = sb.thread.pin();
                sb.vfs.file_table().remove_inflight(&pin, fh)
            };
            if act == FileDescDropAction::ReleaseNow {
                sb.vfs.file_table().finish_release(
                    &sb.thread,
                    sb.vfs.mounts(),
                    sb.vfs.ops_registry(),
                    fh,
                );
            }
        }
        closer.join().unwrap();

        assert_eq!(sb.net.unix().live_count(), 0);
        sb.assert_abstract_rebindable(b"gate_cls_a");
        sb.assert_abstract_rebindable(b"gate_cls_b");
        sb.assert_abstract_rebindable(b"gate_cls_c");
        sb.assert_abstract_rebindable(b"gate_cls_d");
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }
}

#[test]
fn multithreaded_concurrent_cycles_close_sendmsg_recvmsg_and_gc() {
    let sb = TestSandbox::new(15);
    let threads = 4usize;
    let iters = 25usize;
    let barrier = Arc::new(Barrier::new(threads + 1));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let vfs = Arc::clone(&sb.vfs);
        let net = Arc::clone(&sb.net);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = vfs.quiescence().register();
            let fds = FdTable::with_default_limit();
            b.wait();
            for i in 0..iters {
                let (s0, s1) = net
                    .socketpair(&vfs, &t, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
                    .unwrap();
                let (pr, pw) = vfs
                    .create_pipe(&t, &fds, OpenFlags::NONBLOCK.bits())
                    .unwrap();
                let c0 = SendMsgControl {
                    rights_fds: vec![s0 as i32, pw as i32],
                    ..Default::default()
                };
                let c1 = SendMsgControl {
                    rights_fds: vec![s1 as i32],
                    ..Default::default()
                };
                let _ = net.sendmsg(
                    &vfs,
                    &t,
                    &fds,
                    s0,
                    b"a",
                    None,
                    &c0,
                    MsgFlags::EMPTY,
                    TestSandbox::creds(),
                );
                let _ = net.sendmsg(
                    &vfs,
                    &t,
                    &fds,
                    s1,
                    b"b",
                    None,
                    &c1,
                    MsgFlags::EMPTY,
                    TestSandbox::creds(),
                );
                vfs.close(&t, &fds, pw).unwrap();

                if (tid + i) % 3 == 0 {
                    // Half the time receive back and close cleanly instead of leaking.
                    let mut buf = [0u8; 8];
                    if let Ok(out) = net.recvmsg(&vfs, &t, &fds, s1, &mut buf, MsgFlags::EMPTY, 4) {
                        for rfd in out.rights_fds {
                            vfs.close(&t, &fds, rfd as u32).unwrap();
                        }
                    }
                }
                vfs.close(&t, &fds, s0).unwrap();
                vfs.close(&t, &fds, s1).unwrap();
                // Pipe must observe EOF once either our close or the concurrent `gc_thread`
                // finishes its out-of-lock deferred `remove_inflight` teardown.
                let mut pbuf = [0u8; 4];
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match vfs.read(&t, &fds, pr, &mut pbuf) {
                        Ok(0) => break,
                        Err(Errno::EAGAIN) if Instant::now() < deadline => thread::yield_now(),
                        other => panic!("unexpected pipe read result after cycle close: {other:?}"),
                    }
                }
                vfs.close(&t, &fds, pr).unwrap();
            }
        }));
    }

    // Background GC thread hammering `collect_unix_garbage` concurrently with workers!
    let vfs_gc = Arc::clone(&sb.vfs);
    let net_gc = Arc::clone(&sb.net);
    let done = Arc::new(AtomicBool::new(false));
    let done_gc = Arc::clone(&done);
    let b_gc = Arc::clone(&barrier);
    let gc_thread = thread::spawn(move || {
        let t = vfs_gc.quiescence().register();
        b_gc.wait();
        while !done_gc.load(Ordering::Acquire) {
            let _ = net_gc.collect_unix_garbage(&t);
            thread::yield_now();
        }
    });

    for h in handles {
        h.join().unwrap();
    }
    done.store(true, Ordering::Release);
    gc_thread.join().unwrap();

    assert_eq!(sb.net.unix().live_count(), 0);
}
