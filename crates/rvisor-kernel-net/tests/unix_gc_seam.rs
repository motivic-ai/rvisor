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
    FileDescDropAction, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, PollEvents,
    PollFd, PollOutcome, PollPin, ReadinessListener, Vfs,
};
use rvisor_kernel_net::abi::{
    AF_UNIX, DeferredActions, Errno, MsgFlags, PeerCredentials, SOCK_DGRAM, SOCK_STREAM, net_errno,
};
use rvisor_kernel_net::addr::JobId;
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
        let net = NetSubsystem::new_default(JobId::new(1, id));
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

    fn assert_abstract_still_bound(&self, name: &[u8]) {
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
        let err = self.net.bind(
            &self.vfs,
            &self.thread,
            &self.fds,
            probe,
            &LinuxSockAddr::Unix(UnixAddr::Abstract(name.to_vec())),
        );
        assert_eq!(
            err,
            Err(net_errno::EADDRINUSE),
            "expected abstract socket name to remain bound"
        );
        self.vfs.close(&self.thread, &self.fds, probe).unwrap();
    }

    fn drain_hitlist(&self, deferred: &mut DeferredActions) {
        for fd in deferred.released_fds.drain(..) {
            let fh = Handle::<FileDescription>::from_raw_parts(fd.index, fd.generation);
            let act = {
                let pin = self.thread.pin();
                self.vfs.file_table().remove_inflight(&pin, fh)
            };
            if act == FileDescDropAction::ReleaseNow {
                self.vfs.file_table().finish_release(
                    &self.thread,
                    self.vfs.mounts(),
                    self.vfs.ops_registry(),
                    fh,
                );
            }
        }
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
    assert_eq!(counters.drain_pass_limit_hits, 0);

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
    let runs_before = sb.net.unix_gc_counters().collections_run;
    let stats = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats.collected, 0);
    assert!(
        stats.rescued >= 1,
        "rooted cycle candidate must be rescued, got {stats:?}"
    );
    assert!(
        sb.net.unix_gc_counters().collections_run > runs_before,
        "collections_run must advance when scanning a rooted cycle"
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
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
    let runs_before_parent_close = sb.net.unix_gc_counters().collections_run;
    sb.vfs.close(&sb.thread, &sb.fds, c0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, c1).unwrap();
    assert!(
        sb.net.unix_gc_counters().collections_run > runs_before_parent_close,
        "closing parent's c0 must trigger a collection that rescues the fork-rooted cycle"
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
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
    let runs_before_close = sb.net.unix_gc_counters().collections_run;
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    // Zero FDs open anywhere, yet `b` is pinned by the blocked `poll_fds` -> MUST survive!
    assert_eq!(sb.net.unix().live_count(), 2);
    assert!(
        sb.net.unix_gc_counters().collections_run > runs_before_close,
        "closing a must run a collection that rescues the poll-pinned cycle"
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
    let runs_before_explicit = sb.net.unix_gc_counters().collections_run;
    let stats = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats.collected, 0);
    assert_eq!(stats.rescued, 1);
    assert_eq!(
        sb.net.unix_gc_counters().collections_run,
        runs_before_explicit + 1
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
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
    let runs_before_b = sb.net.unix_gc_counters().collections_run;
    let collected_before_b = sb.net.unix_gc_counters().endpoints_collected;
    sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

    // Still pinned by the in-progress syscall: nothing collected!
    assert_eq!(sb.net.unix().live_count(), 2);
    assert!(
        sb.net.unix_gc_counters().collections_run > runs_before_b,
        "closing s1 must trigger a collection that rescues the syscall-pinned cycle"
    );
    assert_eq!(
        sb.net.unix_gc_counters().endpoints_collected,
        collected_before_b
    );
    let runs_before_explicit_b = sb.net.unix_gc_counters().collections_run;
    let stats2 = sb.net.collect_unix_garbage(&sb.thread);
    assert_eq!(stats2.collected, 0);
    assert_eq!(stats2.rescued, 1);
    assert_eq!(
        sb.net.unix_gc_counters().collections_run,
        runs_before_explicit_b + 1
    );
    assert_eq!(
        sb.net.unix_gc_counters().endpoints_collected,
        collected_before_b
    );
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

    // `d` is open so `c` and `pipe` survive; `c` holds an outgoing right (`pw`) so
    // closing `c` runs a collection that rescues `c` (verifies trigger is active).
    assert_eq!(sb.net.unix().live_count(), 2);
    sb.assert_pipe_still_open(pr);
    assert!(
        sb.net.unix_gc_counters().collections_run >= 1,
        "closing candidate c with queued right pw must advance collections_run"
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);

    // Closing `d` drops `d` -> cascades `c` -> cascades `pw`, all via ordinary refcounting!
    sb.vfs.close(&sb.thread, &sb.fds, d).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
    sb.assert_pipe_eof(pr);
    sb.assert_abstract_rebindable(b"chain_c");
    sb.assert_abstract_rebindable(b"chain_d");
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();

    // Positive half: an unreachable 2-socket cycle DOES require and trigger collection,
    // ensuring this test cannot pass with the collector or trigger disabled.
    let (cy0, cy1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let runs_before_cycle = sb.net.unix_gc_counters().collections_run;
    sb.send_rights(&sb.fds, cy0, None, b"0", &[cy0 as i32]);
    sb.send_rights(&sb.fds, cy1, None, b"1", &[cy1 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, cy0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, cy1).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert!(sb.net.unix_gc_counters().collections_run > runs_before_cycle);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 2);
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

    // 3. Positive half: a candidate that DOES hold outgoing `SCM_RIGHTS` edges MUST move
    //    `collections_run` and collect an unreachable cycle (fails if trigger or collector
    //    is disabled).
    let (x, y) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.send_rights(&sb.fds, x, None, b"x", &[x as i32]);
    sb.send_rights(&sb.fds, y, None, b"y", &[y as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, x).unwrap();
    assert!(
        sb.net.unix_gc_counters().collections_run >= 1,
        "candidate with outgoing edges must trigger a collection"
    );
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);
    sb.vfs.close(&sb.thread, &sb.fds, y).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 2);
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
    // All 3 rights on the hitlist (`a`, `b`, and `pw`) are queued for deferred `remove_inflight`.
    assert_eq!(stats.released_foreign_fds, 3);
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
    // GC holds `gc_lock.write()` at a deterministic gate inside `pin_counts` while
    // `sender_thread` runs `sendmsg` targeting the dying candidate `a`. We wait until
    // `pw.inflight_count == 1` (proving `add_inflight` completed and `sender_thread` is
    // parked on `gc_lock.read()`) with zero sleeps. Once GC drops `gc_lock.write()` and
    // releases the hitlist, `sender_thread` either observes `ECONNREFUSED` and rolls back
    // `pw`, or queues `pw` into `a` right before `a`'s ordinary `finish_release` tears down
    // `a` and releases `pw`. Either way, `pw` reaches EOF and zero endpoints leak.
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
        let fh_pw = sb.file_handle(pw);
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
        let stats = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                if !fired.swap(true, Ordering::SeqCst) {
                    gate_in.wait();
                    // Deterministically wait until `sender_thread` has completed
                    // `add_inflight(pw)` and is heading into `gc_lock.read()`.
                    while !sb
                        .vfs
                        .file_table()
                        .pin_counts(&sb.thread.pin(), fh_pw)
                        .is_some_and(|p| p.inflight_count == 1)
                    {
                        thread::yield_now();
                    }
                }
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                sb.vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead))
            },
            &mut deferred,
        );
        sb.drain_hitlist(&mut deferred);
        let send_res = sender_thread.join().unwrap();
        assert!(
            send_res == Ok(4) || send_res == Err(net_errno::ECONNREFUSED),
            "unexpected sendmsg result racing GC: {send_res:?}"
        );
        assert_eq!(stats.collected, 2);

        // `pw`'s inflight_count must be back to 0 so closing `pw` yields EOF!
        sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
        sb.assert_pipe_eof(pr);
        sb.vfs.close(&sb.thread, &sb.fds, sender).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
    }

    // --- Gate B: GC running in the mid-`recvmsg` window (after `unix.recvmsg` popped a
    //     right from the queue, before `transfer_inflight_to_external` executes). Only the
    //     table's own `recvmsg` has this window; `NetSubsystem::recvmsg` moves the reference
    //     under `gc_lock.read()` (see `gate_recvmsg_takes_received_rights_under_gc_read_lock`). ---
    {
        let (s0, s1) = sb
            .net
            .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let s0_h = sb.file_handle(s0);
        sb.send_rights(&sb.fds, s0, None, b"mid", &[s0 as i32]);
        sb.send_rights(&sb.fds, s1, None, b"back", &[s1 as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, s0).unwrap();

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

    // --- Gate C: hitlist GC with an `epoll` poll pin held on a member ---
    // Subcase C1: a poll pin is held on `fh_a` before the scan. It is not a root: the
    // group is collected in this pass, `b` is released at once, and `a` (emptied) is
    // released when the poll pin drops, with no further collection.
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
        let ep_a = {
            let pin = sb.thread.pin();
            let meta = sb.vfs.file_table().meta_lockfree(&pin, fh_a).unwrap();
            rvisor_kernel_net::abi::EndpointId::new(
                (meta.backend_id & 0xFFFF_FFFF) as u32,
                (meta.backend_id >> 32) as u32,
            )
        };
        let ep_b = {
            let fh_b0 = sb.file_handle(b);
            let pin = sb.thread.pin();
            let meta = sb.vfs.file_table().meta_lockfree(&pin, fh_b0).unwrap();
            rvisor_kernel_net::abi::EndpointId::new(
                (meta.backend_id & 0xFFFF_FFFF) as u32,
                (meta.backend_id >> 32) as u32,
            )
        };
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
            // `epoll`'s readiness check pins `fh_a` (no external pin) before the scan.
            assert_eq!(
                sb.vfs.file_table().try_pin_poll(&pin, fh_a),
                PollPin::Pinned
            );
            let pa = sb.vfs.file_table().pin_counts(&pin, fh_a).unwrap();
            assert_eq!(
                (pa.external_pins, pa.inflight_count, pa.poll_pins),
                (0, 1, 1)
            );
        }
        assert_eq!(sb.net.unix().unread_bytes(ep_a).unwrap(), 2);
        assert_eq!(sb.net.unix().unread_bytes(ep_b).unwrap(), 2);

        let stats = sb.net.collect_unix_garbage(&sb.thread);
        assert_eq!(stats.collected, 2);
        assert_eq!(stats.rescued, 0);

        // `b` is gone; `a` has lost its queued rights and its last reference, so it is dead
        // and waits for the poll pin only.
        assert_eq!(sb.net.unix().live_count(), 1);
        sb.assert_abstract_still_bound(b"gate_ep_a");
        sb.assert_abstract_rebindable(b"gate_ep_b");
        sb.assert_pipe_eof(pr);
        {
            let pin = sb.thread.pin();
            let pa = sb.vfs.file_table().pin_counts(&pin, fh_a).unwrap();
            assert_eq!(
                (pa.external_pins, pa.inflight_count, pa.poll_pins, pa.dead),
                (0, 0, 1, true)
            );
        }

        // The readiness check ends: `a` is released by counting, with no collection.
        let runs_before_unpin = sb.net.unix_gc_counters().collections_run;
        sb.vfs.unpin_file_poll(&sb.thread, fh_a);
        assert_eq!(sb.net.unix().live_count(), 0);
        assert_eq!(sb.net.unix_gc_counters().collections_run, runs_before_unpin);
        sb.assert_abstract_rebindable(b"gate_ep_a");
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }

    // Subcase C2: the poll pin is taken AFTER Phase 1 scans `fh_a` (before Phase 4):
    // Phase 4 empties queues without marking `fh_a` dead out of band; `b` releases
    // immediately and `a` releases cleanly via ordinary `ReleaseNow` when the pin drops.
    {
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let b = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_ep2_a".to_vec()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_ep2_b".to_vec()));
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
            .unwrap();
        let (pr, pw) = sb.open_pipe();

        let fh_a = sb.file_handle(a);
        let fh_b = sb.file_handle(b);
        sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
        sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
        sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();

        let pin_b = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), b)
            .unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        {
            let pin = sb.thread.pin();
            assert_eq!(
                sb.vfs.file_table().unpin_external(&pin, pin_b.handle()),
                FileDescDropAction::BecameGcCandidate
            );
        }

        // Take the poll pin on `fh_a` only when `pin_counts` scans `fh_b`
        // (after `fh_a` was already scanned with `ext == 0`).
        let pinned_a = AtomicBool::new(false);
        let mut deferred = DeferredActions::new();
        let stats = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                let res = sb
                    .vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead));
                if fh == fh_b && !pinned_a.swap(true, Ordering::SeqCst) {
                    assert_eq!(
                        sb.vfs.file_table().try_pin_poll(&pin, fh_a),
                        PollPin::Pinned
                    );
                }
                res
            },
            &mut deferred,
        );
        assert_eq!(stats.collected, 2);
        sb.drain_hitlist(&mut deferred);

        // The collection did not kill `fh_a`: the drop of its last in-flight reference marked
        // it dead, and only the poll pin is left on it.
        {
            let pin = sb.thread.pin();
            let pa = sb.vfs.file_table().pin_counts(&pin, fh_a).unwrap();
            assert_eq!(
                (pa.external_pins, pa.inflight_count, pa.poll_pins, pa.dead),
                (0, 0, 1, true)
            );
        }
        assert_eq!(sb.net.unix().live_count(), 1);
        sb.assert_pipe_eof(pr);

        // Dropping `fh_a`'s poll pin releases it.
        let runs_before_unpin = sb.net.unix_gc_counters().collections_run;
        sb.vfs.unpin_file_poll(&sb.thread, fh_a);
        assert_eq!(sb.net.unix().live_count(), 0);
        assert_eq!(
            sb.net.unix_gc_counters().collections_run,
            runs_before_unpin,
            "unpinning emptied member must release via ordinary refcounting, not a second GC"
        );
        sb.assert_abstract_rebindable(b"gate_ep2_a");
        sb.assert_abstract_rebindable(b"gate_ep2_b");
        sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    }

    // --- Gate D: GC racing a concurrent `close` on another thread ---
    // Create `c <-> d` at LOWER slot indices than `a <-> b` so Phase 1 scans `d` as open
    // (`ext == 1`) BEFORE the gate fires on `fh_b` and releases `closer` to close `d`.
    // Thus the main collection collects ONLY `a <-> b` (`stats.collected == 2`), and `c <-> d`
    // MUST be collected by `closer`'s automatic trigger after `gc_lock.write()` drops!
    // With the trigger disabled (mutation (c)), `c <-> d` leaks and Gate D fails deterministically.
    {
        let c = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let d = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let b = sb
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

        let fh_d = sb.file_handle(d);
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

        let saw_d = AtomicBool::new(false);
        let fired = AtomicBool::new(false);
        let mut deferred = DeferredActions::new();
        let stats = sb.net.unix().collect_garbage_vfs(
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = sb.thread.pin();
                let res = sb
                    .vfs
                    .file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead));
                if fh == fh_d {
                    // Confirm `d` was scanned while still externally rooted!
                    assert_eq!(res.map(|(ext, _, _)| ext), Some(1));
                    saw_d.store(true, Ordering::SeqCst);
                }
                if fh == fh_b && !fired.swap(true, Ordering::SeqCst) {
                    assert!(
                        saw_d.load(Ordering::SeqCst),
                        "d must be scanned before the gate releases closer"
                    );
                    gate.wait();
                    // Wait deterministically until `closer` has removed `d` and dropped
                    // its external pin to 0 (and is parked on `gc_lock` in its trigger).
                    while !sb
                        .vfs
                        .file_table()
                        .pin_counts(&sb.thread.pin(), fh_d)
                        .is_some_and(|p| p.external_pins == 0)
                    {
                        thread::yield_now();
                    }
                }
                res
            },
            &mut deferred,
        );
        assert_eq!(
            stats.collected, 2,
            "main pass must collect only a <-> b while d was still open during scan"
        );
        sb.drain_hitlist(&mut deferred);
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
    let iters = 20usize;
    let barrier = Arc::new(Barrier::new(threads + 1));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let vfs = Arc::clone(&sb.vfs);
        let net = Arc::clone(&sb.net);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = vfs.quiescence().register();
            let fds = FdTable::with_default_limit();
            let mut kept_open: Vec<(u32, u32, u8)> = Vec::new();
            b.wait();
            for i in 0..iters {
                // 1. Unreachable cycle closed immediately.
                let (u0, u1) = net
                    .socketpair(&vfs, &t, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
                    .unwrap();
                let (upr, upw) = vfs
                    .create_pipe(&t, &fds, OpenFlags::NONBLOCK.bits())
                    .unwrap();
                let cu0 = SendMsgControl {
                    rights_fds: vec![u0 as i32, upw as i32],
                    ..Default::default()
                };
                let cu1 = SendMsgControl {
                    rights_fds: vec![u1 as i32],
                    ..Default::default()
                };
                assert_eq!(
                    net.sendmsg(
                        &vfs,
                        &t,
                        &fds,
                        u0,
                        b"a",
                        None,
                        &cu0,
                        MsgFlags::EMPTY,
                        TestSandbox::creds(),
                    )
                    .unwrap(),
                    1
                );
                assert_eq!(
                    net.sendmsg(
                        &vfs,
                        &t,
                        &fds,
                        u1,
                        b"b",
                        None,
                        &cu1,
                        MsgFlags::EMPTY,
                        TestSandbox::creds(),
                    )
                    .unwrap(),
                    1
                );
                let handle_of = |fd: u32| {
                    let p = fds.get_and_pin(&t, vfs.file_table(), fd).unwrap();
                    let h = p.handle();
                    vfs.unpin_file(&t, p);
                    h
                };
                let cycle = [handle_of(u0), handle_of(u1), handle_of(upw)];
                vfs.close(&t, &fds, upw).unwrap();
                vfs.close(&t, &fds, u0).unwrap();
                vfs.close(&t, &fds, u1).unwrap();

                // The closes above may find the cycle already emptied by another thread's
                // collection, whose owner then drops the references; that release takes the
                // collector's lock shared and waits behind the thread below that collects in
                // a loop. The bound is for a leak, not for that wait.
                let mut pbuf = [0u8; 4];
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    match vfs.read(&t, &fds, upr, &mut pbuf) {
                        Ok(0) => break,
                        Err(Errno::EAGAIN) if Instant::now() < deadline => thread::yield_now(),
                        other => {
                            let pin = t.pin();
                            let counts = cycle.map(|h| {
                                vfs.file_table().pin_counts(&pin, h).map(|c| {
                                    (c.external_pins, c.inflight_count, c.poll_pins, c.dead)
                                })
                            });
                            panic!(
                                "unexpected pipe read result after cycle close: {other:?}; \
                                 thread {tid} iteration {i}; (external, in flight, poll, dead) \
                                 of [u0, u1, pipe write end]: {counts:?}; counters {:?}; \
                                 live endpoints {}",
                                net.unix_gc_counters(),
                                net.unix().live_count()
                            );
                        }
                    }
                }
                vfs.close(&t, &fds, upr).unwrap();

                // 2. Rooted 2-hop cycle kept open across the storm:
                //    `root` (OPEN) holds `m0` (closed); `m0` holds `m1` (closed) + `rpw` (closed);
                //    `m1` holds `m0`. Both `m0` and `m1` are GC candidates (`ext == 0, inf > 0`),
                //    so removing the rescue pass (mutation (b)) empties `m0`'s queue and destroys
                //    `rpw`/`m1`!
                if i % 4 == 0 {
                    let root = net
                        .socket(&vfs, &t, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
                        .unwrap();
                    let m0 = net
                        .socket(&vfs, &t, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
                        .unwrap();
                    let m1 = net
                        .socket(&vfs, &t, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
                        .unwrap();
                    let root_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(
                        format!("mt_root_{tid}_{i}").into_bytes(),
                    ));
                    let m0_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(
                        format!("mt_m0_{tid}_{i}").into_bytes(),
                    ));
                    let m1_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(
                        format!("mt_m1_{tid}_{i}").into_bytes(),
                    ));
                    net.bind(&vfs, &t, &fds, root, &root_addr).unwrap();
                    net.bind(&vfs, &t, &fds, m0, &m0_addr).unwrap();
                    net.bind(&vfs, &t, &fds, m1, &m1_addr).unwrap();
                    let (rpr, rpw) = vfs
                        .create_pipe(&t, &fds, OpenFlags::NONBLOCK.bits())
                        .unwrap();

                    let cr0 = SendMsgControl {
                        rights_fds: vec![m0 as i32],
                        ..Default::default()
                    };
                    let cr1 = SendMsgControl {
                        rights_fds: vec![m1 as i32, rpw as i32],
                        ..Default::default()
                    };
                    let cr2 = SendMsgControl {
                        rights_fds: vec![m0 as i32],
                        ..Default::default()
                    };
                    assert_eq!(
                        net.sendmsg(
                            &vfs,
                            &t,
                            &fds,
                            m0,
                            b"r0",
                            Some(&root_addr),
                            &cr0,
                            MsgFlags::EMPTY,
                            TestSandbox::creds(),
                        )
                        .unwrap(),
                        2
                    );
                    assert_eq!(
                        net.sendmsg(
                            &vfs,
                            &t,
                            &fds,
                            m1,
                            b"r1",
                            Some(&m0_addr),
                            &cr1,
                            MsgFlags::EMPTY,
                            TestSandbox::creds(),
                        )
                        .unwrap(),
                        2
                    );
                    assert_eq!(
                        net.sendmsg(
                            &vfs,
                            &t,
                            &fds,
                            m0,
                            b"r2",
                            Some(&m1_addr),
                            &cr2,
                            MsgFlags::EMPTY,
                            TestSandbox::creds(),
                        )
                        .unwrap(),
                        2
                    );
                    vfs.close(&t, &fds, rpw).unwrap();
                    vfs.close(&t, &fds, m0).unwrap();
                    vfs.close(&t, &fds, m1).unwrap();
                    kept_open.push((root, rpr, ((tid * 31 + i) & 0x7f) as u8 | 0x20));
                }
            }

            // After the storm, every kept-open root MUST still deliver its entire queued
            // cycle and usable pipe end with zero truncation!
            let mut buf = [0u8; 8];
            for (root, rpr, tag) in kept_open {
                let out0 = net
                    .recvmsg(&vfs, &t, &fds, root, &mut buf, MsgFlags::EMPTY, 4)
                    .unwrap();
                assert_eq!(&buf[..out0.bytes], b"r0");
                assert!(!out0.flags.contains(MsgFlags::CTRUNC));
                assert_eq!(out0.rights_fds.len(), 1);
                let got_m0 = out0.rights_fds[0] as u32;

                let out1 = net
                    .recvmsg(&vfs, &t, &fds, got_m0, &mut buf, MsgFlags::EMPTY, 4)
                    .unwrap();
                assert_eq!(&buf[..out1.bytes], b"r1");
                assert!(!out1.flags.contains(MsgFlags::CTRUNC));
                assert_eq!(out1.rights_fds.len(), 2);
                let got_m1 = out1.rights_fds[0] as u32;
                let got_rpw = out1.rights_fds[1] as u32;

                assert_eq!(vfs.write(&t, &fds, got_rpw, &[tag]).unwrap(), 1);
                let mut rbuf = [0u8; 4];
                assert_eq!(vfs.read(&t, &fds, rpr, &mut rbuf).unwrap(), 1);
                assert_eq!(rbuf[0], tag);

                let out2 = net
                    .recvmsg(&vfs, &t, &fds, got_m1, &mut buf, MsgFlags::EMPTY, 4)
                    .unwrap();
                assert_eq!(&buf[..out2.bytes], b"r2");
                assert!(!out2.flags.contains(MsgFlags::CTRUNC));
                assert_eq!(out2.rights_fds.len(), 1);
                let got_m0_dup = out2.rights_fds[0] as u32;

                for fd in [root, got_m0, got_m1, got_m0_dup, got_rpw, rpr] {
                    vfs.close(&t, &fds, fd).unwrap();
                }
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

// ===========================================================================
// 13. Finding 4: Rescue-stamp filter avoids `epoll_wait` trigger storms,
//     empty-embryo listeners skip trigger, and transient-pin race still collects
// ===========================================================================

#[test]
fn epoll_watched_inflight_socket_does_not_storm_gc_and_collects_on_carrier_close() {
    let sb = TestSandbox::new(16);
    let tasks = Arc::clone(sb.vfs.tasks());
    let main_task = tasks
        .spawn_init_process(&sb.thread, TaskHandleSet::default())
        .unwrap();
    let mut main_thread = sb.vfs.quiescence().register();

    let epfd = sb
        .vfs
        .epoll_create1(&main_thread, &sb.fds, EPOLL_CLOEXEC)
        .unwrap();

    // Watched cycle `w <-> peer`, with `w` also queued inside open `carrier` and holding
    // a queued message with rights (so `w` is ready for `EPOLLIN` on every `epoll_wait`).
    let w = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let peer = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let carrier = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let addr_w = LinuxSockAddr::Unix(UnixAddr::Abstract(b"ep_storm_w".to_vec()));
    let addr_p = LinuxSockAddr::Unix(UnixAddr::Abstract(b"ep_storm_p".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"ep_storm_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &main_thread, &sb.fds, w, &addr_w)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &main_thread, &sb.fds, peer, &addr_p)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &main_thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            w,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0x77,
            }),
        )
        .unwrap();

    sb.send_rights(
        &sb.fds,
        peer,
        Some(&addr_w),
        b"pw",
        &[peer as i32, pw as i32],
    );
    sb.send_rights(&sb.fds, w, Some(&addr_p), b"wp", &[w as i32]);
    sb.send_rights(&sb.fds, w, Some(&addr_c), b"wc", &[w as i32]);
    sb.vfs.close(&main_thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, w).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, peer).unwrap();

    // --- Part (i): 100 level-triggered `epoll_wait` passes raise `collections_run` by <= 1 ---
    let runs_before = sb.net.unix_gc_counters().collections_run;
    let mut events = [EpollEvent { events: 0, data: 0 }; 4];
    for _ in 0..100 {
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
        assert_eq!(wait, EpollWaitOutcome::Ready(1));
        assert_eq!(events[0].data, 0x77);
    }
    let runs_after_100 = sb.net.unix_gc_counters().collections_run;
    assert_eq!(
        runs_after_100, runs_before,
        "a readiness check holds a poll pin, whose release runs no collection"
    );
    assert_eq!(sb.net.unix().live_count(), 3);
    sb.assert_pipe_still_open(pr);

    // --- Part (ii): close a second unrelated cycle half-way through ---
    for _ in 0..50 {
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
        assert_eq!(wait, EpollWaitOutcome::Ready(1));
    }
    assert_eq!(sb.net.unix_gc_counters().collections_run, runs_after_100);

    // Create and close an unrelated cycle: collected immediately!
    let (u0, u1) = sb
        .net
        .socketpair(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let (upr, upw) = sb.open_pipe();
    sb.send_rights(&sb.fds, u0, None, b"u0", &[u0 as i32, upw as i32]);
    sb.send_rights(&sb.fds, u1, None, b"u1", &[u1 as i32]);
    sb.vfs.close(&main_thread, &sb.fds, upw).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, u0).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, u1).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3); // only w, peer, carrier
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 2);
    sb.assert_pipe_eof(upr);
    sb.vfs.close(&main_thread, &sb.fds, upr).unwrap();

    // 50 more `epoll_wait` passes on `w` cost at most 1 more collection!
    let runs_after_unrelated = sb.net.unix_gc_counters().collections_run;
    for _ in 0..50 {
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
        assert_eq!(wait, EpollWaitOutcome::Ready(1));
    }
    let runs_after_second_50 = sb.net.unix_gc_counters().collections_run;
    assert!(
        runs_after_second_50 - runs_after_unrelated <= 1,
        "50 more epoll_wait passes after unrelated cycle must cost <= 1 collection (ran {})",
        runs_after_second_50 - runs_after_unrelated
    );

    // Closing `carrier` drops `w`'s external edge and collects `w <-> peer` + `pw`!
    sb.vfs.close(&main_thread, &sb.fds, carrier).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    sb.assert_abstract_rebindable(b"ep_storm_w");
    sb.assert_abstract_rebindable(b"ep_storm_p");
    sb.assert_abstract_rebindable(b"ep_storm_c");
    sb.assert_pipe_eof(pr);

    sb.vfs.close(&main_thread, &sb.fds, epfd).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, pr).unwrap();
}

#[test]
fn listener_with_rights_free_embryos_skips_gc_trigger() {
    let sb = TestSandbox::new(17);

    // Part (iii): listener with pending connections that carry NO rights (only plain data),
    // passed over an open socket and closed -> `collections_run` MUST NOT move!
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let srv_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_empty_emb_srv".to_vec()));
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
    // Send plain data (no SCM_RIGHTS) into the pending embryo.
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                cli,
                b"plain",
                MsgFlags::EMPTY,
                None,
            )
            .unwrap(),
        5
    );

    let (carrier_r, carrier_w) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.send_rights(&sb.fds, carrier_w, None, b"l", &[srv as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, srv).unwrap();

    assert_eq!(
        sb.net.unix_gc_counters().collections_run,
        0,
        "listener whose pending embryos carry no rights must not trigger GC"
    );

    sb.vfs.close(&sb.thread, &sb.fds, carrier_r).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, carrier_w).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, cli).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().collections_run, 0);

    // Positive counterpart: a listener whose embryo DOES carry a right moves `collections_run`.
    let srv2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let srv2_addr = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gc_rights_emb_srv".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv2, &srv2_addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv2, 8)
        .unwrap();
    let cli2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli2, &srv2_addr)
        .unwrap();
    sb.send_rights(&sb.fds, cli2, None, b"r", &[srv2 as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, srv2).unwrap();
    assert!(sb.net.unix_gc_counters().collections_run >= 1);
    assert_eq!(sb.net.unix().live_count(), 1); // only `cli2`
    sb.vfs.close(&sb.thread, &sb.fds, cli2).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

#[test]
fn gate_epoll_poll_pin_during_gc_is_not_a_root_and_release_waits_for_the_unpin() {
    // A stamped candidate `a` in cycle `a <-> b` is being polled by `epoll` (a poll pin)
    // when `b` closes and triggers collection C2. The poll pin is not a root: C2 collects
    // the cycle. `b` is released at once and `a` when the poll pin drops, by counting,
    // with no third collection and no trigger from the unpin.
    let sb = TestSandbox::new(18);
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_stamp_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_stamp_b".to_vec()));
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

    // Closing `a` while `b` is open runs collection C1, rescuing and stamping `a` with `(C1, G)`.
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    let runs_after_c1 = sb.net.unix_gc_counters().collections_run;
    assert_eq!(runs_after_c1, 1);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 0);

    // `epoll`'s readiness check pins `fh_a`.
    {
        let pin = sb.thread.pin();
        assert_eq!(
            sb.vfs.file_table().try_pin_poll(&pin, fh_a),
            PollPin::Pinned
        );
    }

    // Close `b` on another thread, gated with a barrier so C2 definitely executes while
    // `fh_a` holds the poll pin.
    let before_close = Arc::new(Barrier::new(2));
    let after_close = Arc::new(Barrier::new(2));
    let b_before = Arc::clone(&before_close);
    let b_after = Arc::clone(&after_close);
    let vfs_t = Arc::clone(&sb.vfs);
    let fds_t = Arc::clone(&sb.fds);
    let closer = thread::spawn(move || {
        let t = vfs_t.quiescence().register();
        b_before.wait();
        vfs_t.close(&t, &fds_t, b).unwrap();
        b_after.wait();
    });
    before_close.wait();
    after_close.wait();
    closer.join().unwrap();

    // C2 ran while `fh_a` was being polled and collected the cycle all the same.
    assert_eq!(sb.net.unix_gc_counters().collections_run, runs_after_c1 + 1);
    assert_eq!(sb.net.unix_gc_counters().endpoints_collected, 2);
    assert_eq!(sb.net.unix().live_count(), 1);
    sb.assert_abstract_rebindable(b"gate_stamp_b");
    sb.assert_abstract_still_bound(b"gate_stamp_a");
    sb.assert_pipe_eof(pr);

    // The readiness check ends -> `a` is released; no collection runs for it.
    sb.vfs.unpin_file_poll(&sb.thread, fh_a);
    assert_eq!(sb.net.unix().live_count(), 0);
    assert_eq!(sb.net.unix_gc_counters().collections_run, runs_after_c1 + 1);
    sb.assert_abstract_rebindable(b"gate_stamp_a");
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
}

#[test]
fn non_peek_recvmsg_invalidates_rescue_stamp_before_close() {
    // Regression test for bumping `gc_graph_gen` when non-peek `recvmsg` pops a right:
    // 1. Cycle `a <-> b` + `a` queued in open `carrier`.
    // 2. Closing `a` and `b` runs GC, rescuing and stamping both `a` and `b`.
    // 3. `recvmsg(carrier)` (non-peek) pops `a` into `new_a` (removing edge `carrier -> a`).
    // 4. Closing `new_a` MUST trigger collection and collect `a <-> b` immediately.
    let sb = TestSandbox::new(19);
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
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_stamp_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_stamp_b".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_stamp_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32, pw as i32]);
    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_c), b"ac", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    assert_eq!(sb.net.unix().live_count(), 3);
    assert!(sb.net.unix_gc_counters().collections_run >= 1);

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
            4,
        )
        .unwrap();
    assert_eq!(out.rights_fds.len(), 1);
    let new_a = out.rights_fds[0] as u32;

    // Closing `new_a` leaves `a <-> b` unreachable while `carrier` stays open.
    sb.vfs.close(&sb.thread, &sb.fds, new_a).unwrap();
    assert_eq!(
        sb.net.unix().live_count(),
        1,
        "a <-> b must be collected immediately after closing the non-peek received FD"
    );
    sb.assert_pipe_eof(pr);
    sb.assert_abstract_rebindable(b"recv_stamp_a");
    sb.assert_abstract_rebindable(b"recv_stamp_b");
    sb.vfs.close(&sb.thread, &sb.fds, carrier).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 14. Finding 5: Deterministic test for `sendmsg` extended pin lifetime
//     (catches mutation (d): restoring early unpin before `unix.sendmsg`)
// ===========================================================================

#[test]
fn gate_sendmsg_keeps_pin_across_enqueue_against_concurrent_close() {
    let sb = TestSandbox::new(20);

    // Allocate `dummy` and `sender` at lower slot indices than `a` and `b` so the
    // `pin_counts` gate fires on `dummy` before Phase 1 scans `a` or `b`.
    let dummy = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let sender = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_early_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"gate_early_b".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    // Put `b` + `pw` into `a`, then close `pw` and `b`. Now `a` is open (`ext=1, inf=0`),
    // `b` is closed (`ext=0, inf=1`), and sending `a` into `b` + closing `a` completes `a <-> b`.
    sb.send_rights(
        &sb.fds,
        sender,
        Some(&addr_a),
        b"ba",
        &[b as i32, pw as i32],
    );
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    let fh_dummy = sb.file_handle(dummy);
    let fh_a = sb.file_handle(a);

    let sender_go = Arc::new(Barrier::new(2));
    let close_go = Arc::new(Barrier::new(2));
    let closer_done = Arc::new(AtomicBool::new(false));

    let sender_go_t = Arc::clone(&sender_go);
    let net_t = Arc::clone(&sb.net);
    let vfs_t = Arc::clone(&sb.vfs);
    let fds_t = Arc::clone(&sb.fds);
    let addr_b_t = addr_b.clone();
    let sender_thread = thread::spawn(move || {
        let t = vfs_t.quiescence().register();
        sender_go_t.wait();
        let ctrl = SendMsgControl {
            rights_fds: vec![a as i32],
            ..Default::default()
        };
        net_t.sendmsg(
            &vfs_t,
            &t,
            &fds_t,
            sender,
            b"ab",
            Some(&addr_b_t),
            &ctrl,
            MsgFlags::EMPTY,
            TestSandbox::creds(),
        )
    });

    let close_go_t = Arc::clone(&close_go);
    let closer_done_t = Arc::clone(&closer_done);
    let vfs_c = Arc::clone(&sb.vfs);
    let fds_c = Arc::clone(&sb.fds);
    let closer_thread = thread::spawn(move || {
        let t = vfs_c.quiescence().register();
        close_go_t.wait();
        vfs_c.close(&t, &fds_c, a).unwrap();
        closer_done_t.store(true, Ordering::Release);
    });

    let fired = AtomicBool::new(false);
    let mut deferred = DeferredActions::new();
    let stats = sb.net.unix().collect_garbage_vfs(
        |idx, generation| {
            let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
            if fh == fh_dummy && !fired.swap(true, Ordering::SeqCst) {
                // 1. Release `sender_thread` and wait deterministically until `add_inflight(a)`
                //    has incremented `fh_a.inflight_count` to 1 (while `gc_lock.write()` holds
                //    `sender_thread` before `unix.sendmsg` queues `a` into `b`).
                sender_go.wait();
                while !sb
                    .vfs
                    .file_table()
                    .pin_counts(&sb.thread.pin(), fh_a)
                    .is_some_and(|p| p.inflight_count == 1)
                {
                    thread::yield_now();
                }
                // 2. Release `closer_thread` to close `a` right between `add_inflight` and
                //    `unix.sendmsg`. Under fixed code, `closer_thread` drops `ext: 2 -> 1`
                //    (`Alive`) and finishes immediately without touching `gc_lock`. Under
                //    mutation (d), either `closer_thread` drops `ext: 1 -> 0` and parks on
                //    `gc_lock` (breaking this loop via `external_pins == 0` so `stats.candidates`
                //    becomes 2), or `closer_thread` drops `2 -> 1` and `sender_thread`'s early
                //    unpin fires GC before enqueueing `a` into `b` (leaking `a <-> b`).
                close_go.wait();
                while !closer_done.load(Ordering::Acquire) {
                    if sb
                        .vfs
                        .file_table()
                        .pin_counts(&sb.thread.pin(), fh_a)
                        .is_some_and(|p| p.external_pins == 0)
                    {
                        break;
                    }
                    thread::yield_now();
                }
            }
            let pin = sb.thread.pin();
            sb.vfs
                .file_table()
                .pin_counts(&pin, fh)
                .map(|p| (p.external_pins, p.inflight_count, p.dead))
        },
        &mut deferred,
    );
    sb.drain_hitlist(&mut deferred);
    assert_eq!(sender_thread.join().unwrap(), Ok(2));
    closer_thread.join().unwrap();

    // During the gated scan, only `b` was a candidate (`a` stayed externally pinned by `sendmsg`).
    assert_eq!(
        stats.candidates, 1,
        "a must remain externally pinned until sendmsg finishes enqueueing"
    );
    assert_eq!(stats.collected, 0);

    // Once `sendmsg` enqueued `a` into `b` and then unpinned `a`, `a <-> b` + `pw` must be gone!
    assert_eq!(
        sb.net.unix().live_count(),
        2,
        "cycle a <-> b completed by sendmsg + concurrent close must be collected (not leaked)"
    );
    sb.assert_pipe_eof(pr);
    sb.assert_abstract_rebindable(b"gate_early_a");
    sb.assert_abstract_rebindable(b"gate_early_b");

    sb.vfs.close(&sb.thread, &sb.fds, dummy).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, sender).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 15. Finding 1: `FdTable::get_and_pin` vs `close` on a cycle never resurrects
//     from `external_pins == 0` or truncates a received peer
// ===========================================================================

#[test]
fn concurrent_recvmsg_vs_close_never_truncates_received_cycle_peer() {
    // `FdTable::get_and_pin` has no callback gate seam, so we run a bounded stress loop
    // racing `recvmsg(fd_a)` against `close(fd_a)` on the review's cycle `a <-> b` + pipe.
    let sb = TestSandbox::new(21);
    let iters = 150usize;

    for i in 0..iters {
        let fds = FdTable::with_default_limit();
        // Place `b` at a lower slot index than `a` (matching Finding 1's interleaving).
        let b = sb
            .net
            .socket(&sb.vfs, &sb.thread, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let a = sb
            .net
            .socket(&sb.vfs, &sb.thread, &fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(format!("f1_a_{i}").into_bytes()));
        let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(format!("f1_b_{i}").into_bytes()));
        sb.net.bind(&sb.vfs, &sb.thread, &fds, a, &addr_a).unwrap();
        sb.net.bind(&sb.vfs, &sb.thread, &fds, b, &addr_b).unwrap();
        let (pr, pw) = sb
            .vfs
            .create_pipe(&sb.thread, &fds, OpenFlags::NONBLOCK.bits())
            .unwrap();

        sb.send_rights(&fds, b, Some(&addr_a), b"ba", &[b as i32, pw as i32]);
        sb.send_rights(&fds, a, Some(&addr_b), b"ab", &[a as i32]);
        sb.vfs.close(&sb.thread, &fds, pw).unwrap();
        sb.vfs.close(&sb.thread, &fds, b).unwrap();

        let bar = Arc::new(Barrier::new(2));
        let bar_r = Arc::clone(&bar);
        let vfs_r = Arc::clone(&sb.vfs);
        let net_r = Arc::clone(&sb.net);
        let fds_r = Arc::clone(&fds);
        let reader = thread::spawn(move || {
            let t = vfs_r.quiescence().register();
            bar_r.wait();
            let mut buf = [0u8; 8];
            let mut received_once = false;
            loop {
                match net_r.recvmsg(&vfs_r, &t, &fds_r, a, &mut buf, MsgFlags::DONTWAIT, 4) {
                    Ok(out) => {
                        assert!(!received_once, "only one message was queued on `a`");
                        received_once = true;
                        assert_eq!(&buf[..out.bytes], b"ba");
                        assert!(
                            !out.flags.contains(MsgFlags::CTRUNC),
                            "received rights must never be truncated by GC"
                        );
                        assert_eq!(out.rights_fds.len(), 2);
                        let got_b = out.rights_fds[0] as u32;
                        let got_pw = out.rights_fds[1] as u32;

                        // Received pipe write end must work.
                        assert_eq!(vfs_r.write(&t, &fds_r, got_pw, b"x").unwrap(), 1);
                        let mut pbuf = [0u8; 4];
                        assert_eq!(vfs_r.read(&t, &fds_r, pr, &mut pbuf).unwrap(), 1);
                        assert_eq!(pbuf[0], b'x');

                        // Received cycle peer `b` must still hold `a` intact!
                        let out_b = net_r
                            .recvmsg(&vfs_r, &t, &fds_r, got_b, &mut buf, MsgFlags::EMPTY, 4)
                            .unwrap();
                        assert_eq!(&buf[..out_b.bytes], b"ab");
                        assert!(!out_b.flags.contains(MsgFlags::CTRUNC));
                        assert_eq!(out_b.rights_fds.len(), 1);
                        let got_a = out_b.rights_fds[0] as u32;

                        for fd in [got_b, got_pw, got_a] {
                            vfs_r.close(&t, &fds_r, fd).unwrap();
                        }
                    }
                    Err(Errno::EAGAIN) => thread::yield_now(),
                    Err(Errno::EBADF) => break,
                    Err(other) => panic!("unexpected recvmsg error racing close: {other:?}"),
                }
            }
        });

        bar.wait();
        sb.vfs.close(&sb.thread, &fds, a).unwrap();
        reader.join().unwrap();

        let mut pbuf = [0u8; 4];
        assert_eq!(sb.vfs.read(&sb.thread, &fds, pr, &mut pbuf), Ok(0));
        sb.vfs.close(&sb.thread, &fds, pr).unwrap();
        assert_eq!(sb.net.unix().live_count(), 0);
    }
}

// ===========================================================================
// 16. Finding 2: `MSG_PEEK` pins under `gc_lock.read()` before install
// ===========================================================================

#[test]
fn gate_msg_peek_pins_under_gc_read_lock_before_install() {
    let sb = TestSandbox::new(22);

    // Exact Finding 2 interleaving: cycle `a <-> b` (`b` at lower slot index, holding `a`;
    // `a` holding `b` + `pw`), plus `a` also queued in open socket `carrier`.
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let carrier = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"f2_peek_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"f2_peek_b".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"f2_peek_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    let fh_a = sb.file_handle(a);
    let carrier_ep = {
        let fh_c = sb.file_handle(carrier);
        let pin = sb.thread.pin();
        let meta = sb.vfs.file_table().meta_lockfree(&pin, fh_c).unwrap();
        rvisor_kernel_net::abi::EndpointId::new(
            (meta.backend_id & 0xFFFF_FFFF) as u32,
            (meta.backend_id >> 32) as u32,
        )
    };

    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32, pw as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_c), b"ac", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    // Thread 1 calls `UnixTable::recvmsg_taking_rights` (pinning `fh_a` under `gc_lock.read()`),
    // then PAUSES BEFORE installing `fh_a` into `fd_table`!
    let mut buf = [0u8; 8];
    let mut deferred = DeferredActions::new();
    let peeked = sb
        .net
        .unix()
        .recvmsg_taking_rights(
            carrier_ep,
            &mut buf,
            MsgFlags::PEEK,
            RecvControlLimit { max_rights: 4 },
            &mut deferred,
            |fd_h, _peek| {
                let fh = Handle::<FileDescription>::from_raw_parts(fd_h.index, fd_h.generation);
                let pin = sb.thread.pin();
                sb.vfs.file_table().try_pin_external(&pin, fh)
            },
        )
        .unwrap();
    assert_eq!(&buf[..peeked.bytes], b"ac");
    assert_eq!(peeked.rights.len(), 1);
    assert_eq!(peeked.rights[0].index, fh_a.index);
    assert_eq!(peeked.rights[0].generation, fh_a.generation);

    // GATE: Thread 2 pops `carrier` with `max_rights = 0` (`MSG_CTRUNC`, dropping `carrier`'s
    // in-flight reference to `a`) AND runs an explicit GC pass BEFORE Thread 1 installs `fh_a`!
    let net_t = Arc::clone(&sb.net);
    let vfs_t = Arc::clone(&sb.vfs);
    let fds_t = Arc::clone(&sb.fds);
    let drainer = thread::spawn(move || {
        let t = vfs_t.quiescence().register();
        let mut dbuf = [0u8; 8];
        let out = net_t
            .recvmsg(&vfs_t, &t, &fds_t, carrier, &mut dbuf, MsgFlags::EMPTY, 0)
            .unwrap();
        assert!(out.flags.contains(MsgFlags::CTRUNC));
        let stats = net_t.collect_unix_garbage(&t);
        assert_eq!(stats.collected, 0);
    });
    drainer.join().unwrap();

    // Because `fh_a` was already pinned under `gc_lock.read()`, BOTH `a` and `b` survived!
    assert_eq!(sb.net.unix().live_count(), 3);
    let peek_a = sb.fds.alloc_fd(fh_a, false).unwrap();

    // Verify `peek_a` delivers intact `b` and usable `pw`, and `b` delivers `a`!
    let out_a = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peek_a,
            &mut buf,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..out_a.bytes], b"ba");
    assert!(!out_a.flags.contains(MsgFlags::CTRUNC));
    assert_eq!(out_a.rights_fds.len(), 2);
    let got_b = out_a.rights_fds[0] as u32;
    let got_pw = out_a.rights_fds[1] as u32;

    assert_eq!(sb.vfs.write(&sb.thread, &sb.fds, got_pw, b"ok").unwrap(), 2);
    let mut pbuf = [0u8; 4];
    assert_eq!(sb.vfs.read(&sb.thread, &sb.fds, pr, &mut pbuf), Ok(2));
    assert_eq!(&pbuf[..2], b"ok");

    let out_b = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            got_b,
            &mut buf,
            MsgFlags::EMPTY,
            4,
        )
        .unwrap();
    assert_eq!(&buf[..out_b.bytes], b"ab");
    assert_eq!(out_b.rights_fds.len(), 1);
    let got_a = out_b.rights_fds[0] as u32;

    for fd in [peek_a, got_b, got_pw, got_a, carrier, pr] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
    assert_eq!(sb.net.unix().live_count(), 0);

    // Also verify `NetSubsystem::recvmsg(MSG_PEEK)` releases every pin on `alloc_fd` EMFILE.
    let small_fds = FdTable::new(3);
    let (s0, s1) = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &small_fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let extra = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &small_fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    let extra_h = {
        let p = small_fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), extra)
            .unwrap();
        let h = p.handle();
        sb.vfs.unpin_file(&sb.thread, p);
        h
    };
    sb.send_rights(&small_fds, s0, None, b"em", &[extra as i32]);
    // Table is full (3/3 slots used): `MSG_PEEK` pins `extra`, `alloc_fd` fails with EMFILE,
    // and the seam MUST release the pin so `extra` stays at `ext == 1, inf == 1`!
    let out_em = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &small_fds,
            s1,
            &mut buf,
            MsgFlags::PEEK,
            4,
        )
        .unwrap();
    assert!(out_em.flags.contains(MsgFlags::CTRUNC));
    assert!(out_em.rights_fds.is_empty());
    {
        let pin = sb.thread.pin();
        let pe = sb.vfs.file_table().pin_counts(&pin, extra_h).unwrap();
        assert_eq!((pe.external_pins, pe.inflight_count), (1, 1));
    }
    for fd in [extra, s0, s1] {
        sb.vfs.close(&sb.thread, &small_fds, fd).unwrap();
    }
    assert_eq!(sb.net.unix().live_count(), 0);
}

#[test]
fn gate_recvmsg_takes_received_rights_under_gc_read_lock() {
    let sb = TestSandbox::new(23);

    // Cycle `a <-> b` (`a` also holds `pw`), with `a` queued once more in open `carrier`.
    let b = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let a = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let carrier = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let addr_a = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_gate_a".to_vec()));
    let addr_b = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_gate_b".to_vec()));
    let addr_c = LinuxSockAddr::Unix(UnixAddr::Abstract(b"recv_gate_c".to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, a, &addr_a)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, b, &addr_b)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, carrier, &addr_c)
        .unwrap();
    let (pr, pw) = sb.open_pipe();

    let fh_a = sb.file_handle(a);
    let carrier_ep = {
        let fh_c = sb.file_handle(carrier);
        let pin = sb.thread.pin();
        let meta = sb.vfs.file_table().meta_lockfree(&pin, fh_c).unwrap();
        rvisor_kernel_net::abi::EndpointId::new(
            (meta.backend_id & 0xFFFF_FFFF) as u32,
            (meta.backend_id >> 32) as u32,
        )
    };

    sb.send_rights(&sb.fds, b, Some(&addr_a), b"ba", &[b as i32, pw as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_b), b"ab", &[a as i32]);
    sb.send_rights(&sb.fds, a, Some(&addr_c), b"ac", &[a as i32]);
    sb.vfs.close(&sb.thread, &sb.fds, pw).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();

    // A collection is started while the receive holds `a` out of `carrier`'s queue with its
    // reference not yet moved. It must wait for the receive: a pass that ran in that window
    // would stamp the cycle as rescued by a reference that is about to become an ordinary
    // descriptor, and the close of that descriptor would then skip the collection.
    let collected = AtomicBool::new(false);
    let mut collector_parts = Some((Arc::clone(&sb.net), Arc::clone(&sb.vfs)));
    let mut buf = [0u8; 8];
    let mut deferred = DeferredActions::new();
    let (received, stats) = thread::scope(|s| {
        let mut collector = None;
        let received = sb
            .net
            .unix()
            .recvmsg_taking_rights(
                carrier_ep,
                &mut buf,
                MsgFlags::EMPTY,
                RecvControlLimit { max_rights: 4 },
                &mut deferred,
                |fd_h, peek| {
                    assert!(!peek);
                    let (net_t, vfs_t) = collector_parts.take().unwrap();
                    let collected = &collected;
                    collector = Some(s.spawn(move || {
                        let t = vfs_t.quiescence().register();
                        let stats = net_t.collect_unix_garbage(&t);
                        collected.store(true, Ordering::SeqCst);
                        stats
                    }));
                    thread::sleep(Duration::from_millis(100));
                    assert!(
                        !collected.load(Ordering::SeqCst),
                        "a collection ran between the queue read and the reference move"
                    );
                    let fh = Handle::<FileDescription>::from_raw_parts(fd_h.index, fd_h.generation);
                    let pin = sb.thread.pin();
                    sb.vfs.file_table().transfer_inflight_to_external(&pin, fh)
                },
            )
            .unwrap();
        (received, collector.unwrap().join().unwrap())
    });
    assert_eq!(&buf[..received.bytes], b"ac");
    assert_eq!(received.rights.len(), 1);
    assert_eq!(received.rights[0].index, fh_a.index);
    assert_eq!(received.rights[0].generation, fh_a.generation);
    assert_eq!(stats.collected, 0);
    assert_eq!(sb.net.unix().live_count(), 3);
    {
        let pin = sb.thread.pin();
        let c = sb.vfs.file_table().pin_counts(&pin, fh_a).unwrap();
        assert_eq!((c.external_pins, c.inflight_count), (1, 1));
    }

    // Closing the received descriptor leaves the cycle unreachable: this close must collect it.
    let got_a = sb.fds.alloc_fd(fh_a, false).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, got_a).unwrap();
    assert_eq!(sb.net.unix().live_count(), 1);
    sb.assert_pipe_eof(pr);

    sb.vfs.close(&sb.thread, &sb.fds, carrier).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, pr).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

/// File operations that record the pin counts of their own description at every readiness
/// check.
struct PinProbeOps {
    vfs: OnceLock<std::sync::Weak<Vfs>>,
    seen: Mutex<Vec<(u32, u32, u32)>>,
}

impl FileOps for PinProbeOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        if let Some(vfs) = self.vfs.get().and_then(std::sync::Weak::upgrade) {
            let pin = ctx.thread.pin();
            if let Some(c) = vfs.file_table().pin_counts(&pin, ctx.file) {
                self.seen
                    .lock()
                    .unwrap()
                    .push((c.external_pins, c.inflight_count, c.poll_pins));
            }
        }
        PollEvents::IN
    }

    fn register_waiter(
        &self,
        _ctx: &FileOpContext<'_>,
        _listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        Ok(1)
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

#[test]
fn epoll_readiness_check_holds_a_poll_pin_and_no_external_pin() {
    let sb = TestSandbox::new(24);
    let tasks = Arc::clone(sb.vfs.tasks());
    let main_task = tasks
        .spawn_init_process(&sb.thread, TaskHandleSet::default())
        .unwrap();
    let mut main_thread = sb.vfs.quiescence().register();

    let kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 9);
    let probe = Arc::new(PinProbeOps {
        vfs: OnceLock::new(),
        seen: Mutex::new(Vec::new()),
    });
    probe.vfs.set(Arc::downgrade(&sb.vfs)).unwrap();
    sb.vfs
        .register_file_ops(kind, Arc::clone(&probe) as Arc<dyn FileOps>);

    let epfd = sb
        .vfs
        .epoll_create1(&main_thread, &sb.fds, EPOLL_CLOEXEC)
        .unwrap();
    let fd = sb
        .vfs
        .create_anon_fd(&main_thread, &sb.fds, kind, OpenFlags::RDWR, 1, 0)
        .unwrap();
    let fh = sb.file_handle(fd);
    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            fd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0x9,
            }),
        )
        .unwrap();

    // Leave the description alive in flight only, still registered.
    {
        let pin = sb.thread.pin();
        assert!(sb.vfs.file_table().add_inflight(&pin, fh));
    }
    sb.vfs.close(&main_thread, &sb.fds, fd).unwrap();
    probe.seen.lock().unwrap().clear();

    // It still reports events, and while it is being asked it holds one poll pin and no
    // external pin: a descriptor lookup at that moment finds nothing to pin.
    let mut events = [EpollEvent { events: 0, data: 0 }; 4];
    for _ in 0..3 {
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
        assert_eq!(wait, EpollWaitOutcome::Ready(1));
        assert_eq!(events[0].data, 0x9);
    }
    let seen = probe.seen.lock().unwrap().clone();
    assert!(seen.len() >= 3, "readiness checks seen: {seen:?}");
    assert!(
        seen.iter().all(|c| *c == (0, 1, 1)),
        "(external, in flight, poll) at each readiness check: {seen:?}"
    );
    {
        let pin = sb.thread.pin();
        let c = sb.vfs.file_table().pin_counts(&pin, fh).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.poll_pins), (0, 1, 0));
        assert_eq!(
            sb.vfs.file_table().remove_inflight(&pin, fh),
            FileDescDropAction::ReleaseNow
        );
    }
    sb.vfs
        .file_table()
        .finish_release(&sb.thread, sb.vfs.mounts(), sb.vfs.ops_registry(), fh);
    sb.vfs.close(&main_thread, &sb.fds, epfd).unwrap();
}

#[test]
fn a_restored_listener_queued_in_its_own_pending_connection_is_collected() {
    const NAME: &[u8] = b"gc_restored_self";
    let addr = LinuxSockAddr::Unix(UnixAddr::Abstract(NAME.to_vec()));
    let sb = TestSandbox::new(25);
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv, &addr)
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 8).unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();

    let domain2 = QuiescenceDomain::new();
    let thread2 = domain2.register();
    let vfs2 = Vfs::new(Arc::clone(&domain2)).unwrap();
    let net2 = NetSubsystem::new_default(JobId::new(1, 26));
    net2.register_with_vfs(&vfs2);
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    let fds2 = &restored.fd_tables[&1];

    let cli = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, fds2, cli, &addr).unwrap();
    let ctrl = SendMsgControl {
        rights_fds: vec![srv as i32],
        ..Default::default()
    };
    net2.sendmsg(
        &vfs2,
        &thread2,
        fds2,
        cli,
        b"self_l",
        None,
        &ctrl,
        MsgFlags::EMPTY,
        TestSandbox::creds(),
    )
    .unwrap();
    assert_eq!(net2.unix().live_count(), 3);

    vfs2.close(&thread2, fds2, srv).unwrap();
    assert_eq!(net2.unix().live_count(), 1);
    let probe = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, fds2, probe, &addr)
        .expect("the collected listener's name is free");

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(net2.unix().live_count(), 0);
}
