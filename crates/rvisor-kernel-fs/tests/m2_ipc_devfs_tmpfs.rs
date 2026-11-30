#![forbid(unsafe_code)]

//! Comprehensive tests for M2 `rvisor-kernel-fs` packages:
//! - Package F11: Pipes (`pipe2`, `PIPE_BUF` atomicity, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`,
//!   `O_NONBLOCK`, `EPIPE`, EOF/`POLLHUP`, multi-threaded blocking, interruptible signal/stop)
//! - Package F6: PTY + POSIX Line Discipline (`/dev/ptmx`, dynamic `/dev/pts/<n>`,
//!   canonical/raw modes, `VERASE`/`VKILL`/`VEOF`/`ICRNL`/`ECHO`/`OPOST|ONLCR`,
//!   `ISIG` + `TIOCSWINSZ` signal delivery strictly outside `PipeOrSocket`, `/dev/tty`)
//! - Package F8: `eventfd` (`EFD_SEMAPHORE`, `EFD_NONBLOCK`, overflow blocking, `u64::MAX`),
//!   `poll`/`select` (RAII wait-entry cleanup), and `epoll` (LT / `EPOLLET` / `EPOLLONESHOT` /
//!   `EPOLLHUP` / `EPOLLERR`, `DeferredList` lock-order `120 -> 130 -> 150`, nested epoll +
//!   `-ELOOP`, `sandbox_epoch` clone rescan Hazard A:F9.3, closed-FD auto-cleanup)
//! - Package W1: `tmpfs` (`max_bytes`/`max_inodes` `-ENOSPC`, truncate, `chmod`, `utimens`,
//!   open-unlinked accounting) and `devfs` (`/dev/null`, `/dev/zero`, `/dev/full`,
//!   `/dev/random`, `/dev/urandom` via Rule-H1 `Host::fill_random`, `/dev/stdin|stdout|stderr`,
//!   `/dev/ptmx` + `/dev/pts/<n>` end-to-end).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGUSR1, SIGWINCH, SigInfo};
use rvisor_kernel_core::kind::{FsContext, Task};
use rvisor_kernel_core::{
    CacheMode, Host, HostError, HostRegion, RegionId, enter_scoped_host, init_host,
};
use rvisor_kernel_fs::{
    AttrTree, CallerFile, CreateInodeSpec, DEFAULT_PIPE_CAPACITY, DeviceMapping, ECHO, ECHONL,
    EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL,
    EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLHUP, EPOLLIN, EPOLLONESHOT, EpollEvent,
    EpollWaitOutcome, EventCounterAttr, FD_CLOEXEC, FIONREAD, FdTable, FileKind, FileOpContext,
    FileOps, GuestMemoryIo, ICANON, IoctlFileContext, MAX_FILE_KINDS, MemFs, MmapRequest,
    MountFlags, O_CLOEXEC, O_NONBLOCK, OPOST, OpenFlags, PIPE_BUF, PollEvents, PollFd, PollOutcome,
    PtyIoctl, PtyIoctlResult, PtySignalEvent, PtySignalSink, S_IFCHR, S_IFIFO, S_IFMT, S_ISVTX,
    SeekFrom, TIOCGPGRP, TIOCGPTN, TIOCSPGRP, TIOCSPTLCK, Termios, TmpFsConfig, UtimeSpec, VERASE,
    VMIN, VTIME, Vfs, Winsize, major, makedev, minor,
};
use rvisor_kernel_table::{
    Handle, PrivateOwner, QuiescenceDomain, RegisteredThread, held_lock_count,
};
use rvisor_kernel_task::{
    ClockId, ClockOffsets, ClockRebase, SpawnedTask, StopTheWorldCoordinator, TaskHandleSet,
    TaskTables,
};

// ---------------------------------------------------------------------------
// 100% safe Rule-H1 TestHost tracking `fill_random` calls
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct M2TestHost {
    next_id: AtomicU64,
    fill_random_calls: AtomicUsize,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl M2TestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            fill_random_calls: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    fn fill_random_calls(&self) -> usize {
        self.fill_random_calls.load(Ordering::Acquire)
    }
}

impl Host for M2TestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0xA5u8; 4096]); pages].into_boxed_slice();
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
        let seq = self.fill_random_calls.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        let mut s = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
        for byte in buf.iter_mut() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            // Ensure non-zero pattern across any buffer length for test verification.
            *byte = (s as u8) | 0x01;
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
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn test_host() -> &'static M2TestHost {
    static HOST: OnceLock<M2TestHost> = OnceLock::new();
    let h = HOST.get_or_init(M2TestHost::new);
    let _ = init_host(h);
    h
}

struct TestEnv {
    domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
}

impl TestEnv {
    fn new() -> Self {
        let _ = test_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        let thread = domain.register();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        Self {
            domain,
            tasks,
            vfs,
            _root_mem: root_mem,
            thread,
            fs_ctx,
            fds,
        }
    }

    fn spawn_task(&self) -> SpawnedTask {
        self.tasks
            .spawn_init_process(&self.thread, TaskHandleSet::default())
            .unwrap()
    }

    fn spawn_worker_task(&self) -> (Handle<Task>, PrivateOwner<Task>) {
        let sp = self
            .tasks
            .spawn_init_process(&self.thread, TaskHandleSet::default())
            .unwrap();
        (sp.task, sp.owner)
    }
}

/// Wait until a task enters `WaitKind::Interruptible` (with generous upper bound so CI never flakes).
fn wait_until_blocked(tasks: &TaskTables, task: Handle<Task>) {
    for _ in 0..2_000 {
        if tasks.waiters().is_in_interruptible_wait(task) {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("task {task:?} did not enter interruptible wait in time");
}

// Unused helper alias check (silenced via local alias to confirm clean imports).
#[allow(dead_code)]
type _CheckTaskTables = TaskTables;

// ===========================================================================
// 1. Package F11: Pipes
// ===========================================================================

#[test]
fn pipe_basic_nonblock_capacity_f_setpipe_sz_and_errors() {
    let env = TestEnv::new();

    // Invalid flags rejected with EINVAL.
    assert_eq!(
        env.vfs.create_pipe(&env.thread, &env.fds, 0xFFFF_FFFF),
        Err(Errno::EINVAL)
    );

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK | O_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(rfd).unwrap(), FD_CLOEXEC);
    assert_eq!(env.fds.get_fd_flags(wfd).unwrap(), FD_CLOEXEC);
    assert_eq!(env.vfs.pipe_store().active_count(), 1);

    // Default capacity = 64 KiB.
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, rfd).unwrap(),
        DEFAULT_PIPE_CAPACITY
    );
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, wfd).unwrap(),
        DEFAULT_PIPE_CAPACITY
    );

    // Non-seekable & wrong-end read/write errors.
    assert_eq!(
        env.vfs
            .lseek(&env.thread, &env.fds, rfd, SeekFrom::Start(0)),
        Err(Errno::ESPIPE)
    );
    let mut tmp = [0u8; 8];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, wfd, &mut tmp),
        Err(Errno::EBADF)
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, rfd, b"nope"),
        Err(Errno::EBADF)
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut tmp),
        Err(Errno::EAGAIN)
    );

    // fstat reports S_IFIFO.
    let st = env.vfs.fstat(&env.thread, &env.fds, rfd).unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFIFO);

    // Write + FIONREAD + F_SETPIPE_SZ shrink/busy/grow.
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, b"hello pipe")
            .unwrap(),
        10
    );
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        10
    );

    // Shrink to 4096 (PIPE_BUF) succeeds because only 10 bytes buffered.
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 4096)
            .unwrap(),
        4096
    );
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, rfd).unwrap(),
        4096
    );

    // Fill > 4096 after growing to 8192, then verify shrinking to 4096 fails with EBUSY.
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 8192)
            .unwrap(),
        8192
    );
    let big = vec![0x42u8; 5000];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &big).unwrap(),
        5000
    );
    assert_eq!(
        env.vfs.pipe_set_size(&env.thread, &env.fds, wfd, 4096),
        Err(Errno::EBUSY)
    );
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 16 * 1024 * 1024),
        Err(Errno::EINVAL)
    );

    // Drain and verify exact FIFO ordering.
    let mut out = vec![0u8; 5010];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut out).unwrap(),
        5010
    );
    assert_eq!(&out[..10], b"hello pipe");
    assert!(out[10..].iter().all(|&b| b == 0x42));

    // Close both ends -> zero leaked pipes.
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_buf_atomicity_and_concurrent_atomic_writers() {
    let env = TestEnv::new();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 8192)
            .unwrap(),
        8192
    );

    // Fill 4097 bytes -> leaves 4095 (< PIPE_BUF) free.
    let pre = vec![0x11u8; 4097];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &pre).unwrap(),
        4097
    );

    // Atomic write of exactly PIPE_BUF (4096) MUST fail with EAGAIN (0 bytes written).
    let atomic_chunk = vec![0x22u8; PIPE_BUF];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &atomic_chunk),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        4097
    );

    // Non-atomic write (> PIPE_BUF) may partially fill the remaining 4095 bytes.
    let non_atomic = vec![0x33u8; PIPE_BUF + 100];
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, &non_atomic)
            .unwrap(),
        4095
    );
    // Now full -> EAGAIN.
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, b"x"),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, wfd).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();

    // Multi-threaded atomic PIPE_BUF writers: 4 threads x 32 writes of 4096 identical tag bytes.
    let (rfd2, wfd2) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let writers = 4usize;
    let msgs_per_writer = 32usize;
    let barrier = Arc::new(Barrier::new(writers + 1));

    let mut handles = Vec::new();
    for id in 0..writers {
        let domain = Arc::clone(&env.domain);
        let tasks = Arc::clone(&env.tasks);
        let vfs = Arc::clone(&env.vfs);
        let fds = Arc::clone(&env.fds);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut reg = domain.register();
            let sp = tasks
                .spawn_init_process(&reg, TaskHandleSet::default())
                .unwrap();
            let msg = vec![(0xA0 + id) as u8; PIPE_BUF];
            bar.wait();
            for _ in 0..msgs_per_writer {
                let n = vfs
                    .write_blocking(&fds, wfd2, &msg, &sp.owner, &mut reg)
                    .unwrap();
                assert_eq!(n, PIPE_BUF);
            }
        }));
    }

    let mut reader_reg = env.domain.register();
    let reader_sp = env
        .tasks
        .spawn_init_process(&reader_reg, TaskHandleSet::default())
        .unwrap();
    barrier.wait();

    let total_msgs = writers * msgs_per_writer;
    let mut counts = [0usize; 4];
    let mut buf = vec![0u8; PIPE_BUF];
    for _ in 0..total_msgs {
        let mut got = 0usize;
        while got < PIPE_BUF {
            let n = env
                .vfs
                .read_blocking(
                    &env.fds,
                    rfd2,
                    &mut buf[got..],
                    &reader_sp.owner,
                    &mut reader_reg,
                )
                .unwrap();
            assert!(n > 0);
            got += n;
        }
        let tag = buf[0];
        assert!(
            buf.iter().all(|&b| b == tag),
            "PIPE_BUF write was interleaved!"
        );
        counts[(tag - 0xA0) as usize] += 1;
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(counts, [msgs_per_writer; 4]);

    env.vfs.close(&env.thread, &env.fds, rfd2).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd2).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_blocking_producer_consumer_eof_epipe_dup_and_poll_masks() {
    let env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();

    // Initial masks: empty open pipe.
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, wfd).unwrap(),
        PollEvents::OUT | PollEvents::WRNORM
    );

    // Transfer 256 KiB (4x default pipe capacity) across threads.
    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();

    let domain = Arc::clone(&env.domain);
    let tasks = Arc::clone(&env.tasks);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let wfd_dup = env.vfs.dup(&env.thread, &env.fds, wfd).unwrap();

    let producer = thread::spawn(move || {
        let mut reg = domain.register();
        let sp = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap();
        let n = vfs
            .write_blocking(&fds, wfd, &payload, &sp.owner, &mut reg)
            .unwrap();
        assert_eq!(n, payload.len());
        // Closing original wfd while wfd_dup stays open must NOT produce EOF yet.
        vfs.close(&reg, &fds, wfd).unwrap();
        // Send one final trailer byte through the dup'd write end, then close it.
        assert_eq!(
            vfs.write_blocking(&fds, wfd_dup, b"!", &sp.owner, &mut reg)
                .unwrap(),
            1
        );
        vfs.close(&reg, &fds, wfd_dup).unwrap();
    });

    let mut reader_reg = env.domain.register();
    let reader_sp = env
        .tasks
        .spawn_init_process(&reader_reg, TaskHandleSet::default())
        .unwrap();
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = env
            .vfs
            .read_blocking(&env.fds, rfd, &mut chunk, &reader_sp.owner, &mut reader_reg)
            .unwrap();
        if n == 0 {
            break;
        }
        received.extend_from_slice(&chunk[..n]);
    }
    producer.join().unwrap();

    assert_eq!(received.len(), expected.len() + 1);
    assert_eq!(&received[..expected.len()], expected.as_slice());
    assert_eq!(*received.last().unwrap(), b'!');

    // After all writers close and buffer drained -> POLLHUP on read end.
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::HUP
    );
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();

    // Reader close -> POLLERR and EPIPE on write end!
    let (r2, w2) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, w2).unwrap(),
        PollEvents::ERR | PollEvents::OUT | PollEvents::WRNORM
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, w2, b"boom"),
        Err(Errno::EPIPE)
    );
    assert_eq!(
        env.vfs
            .write_blocking(&env.fds, w2, b"boom", &reader_sp.owner, &mut reader_reg),
        Err(Errno::EPIPE)
    );
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_interruptible_signal_and_stop_wakeup_zero_leaked_entries() {
    let env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let pipe_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    let pipe = env.vfs.pipe_store().get(pipe_id).unwrap();

    // 1. Signal interruption -> Errno::EINTR.
    let (task1, owner1) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader1 = thread::spawn(move || {
        let mut reg = domain.register();
        let mut buf = [0u8; 16];
        vfs.read_blocking(&fds, rfd, &mut buf, &owner1, &mut reg)
    });
    wait_until_blocked(&env.tasks, task1);
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(1)
    );

    env.tasks
        .queue_task_signal(task1, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(reader1.join().unwrap(), Err(Errno::EINTR));
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(0)
    );

    // 2. Stop-the-world / task-stop interruption -> Errno::ERESTARTNOINTR (restartable!).
    let (task2, owner2) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader2 = thread::spawn(move || {
        let mut reg = domain.register();
        let mut buf = [0u8; 16];
        vfs.read_blocking(&fds, rfd, &mut buf, &owner2, &mut reg)
    });
    wait_until_blocked(&env.tasks, task2);
    env.tasks.request_task_stop(task2);
    assert_eq!(reader2.join().unwrap(), Err(Errno::ERESTARTNOINTR));
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(0)
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
}

// ===========================================================================
// 2. Package F6: PTY & POSIX Line Discipline
// ===========================================================================

struct RecordingSignalSink {
    events: Mutex<Vec<PtySignalEvent>>,
    tasks: Arc<TaskTables>,
    target_task: Option<Handle<Task>>,
}

impl PtySignalSink for RecordingSignalSink {
    fn on_signal(&self, event: PtySignalEvent) {
        // CRITICAL: Verify zero kernel locks are held when PtySignalSink runs!
        assert_eq!(
            held_lock_count(),
            0,
            "PtySignalSink invoked while holding kernel locks!"
        );
        self.events.lock().unwrap().push(event);
        // Exercise acquiring LockLevel::ThreadGroupSignal (80) from inside the callback:
        // would panic immediately if `PipeOrSocket (120)` were still held!
        if let Some(t) = self.target_task {
            let reg = self.tasks.quiescence().register();
            let _ = self
                .tasks
                .queue_task_signal(t, event.signo, SigInfo::default(), &reg);
        }
    }
}

#[test]
fn pty_ptmx_lock_unlock_devpts_and_all_ioctls() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // Open /dev/ptmx -> allocates PTY 0, publishes /dev/pts/0, starts locked.
    let master0 = env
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
    let ptn = env
        .vfs
        .ioctl(&env.thread, &env.fds, master0, TIOCGPTN, 0)
        .unwrap();
    assert_eq!(ptn, 0);
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TiocGPtn)
            .unwrap(),
        PtyIoctlResult::U32(0)
    );

    // /dev/pts/0 exists with S_IFCHR and major 136, minor 0.
    let st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/dev/pts/0")
        .unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFCHR);
    assert_eq!(major(st.rdev), 136);
    assert_eq!(minor(st.rdev), 0);

    // Opening /dev/pts/0 while locked fails with EIO.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0
        ),
        Err(Errno::EIO)
    );

    // Unlock via TIOCSPTLCK(0), then open /dev/pts/0 succeeds!
    env.vfs
        .ioctl(&env.thread, &env.fds, master0, TIOCSPTLCK, 0)
        .unwrap();
    let slave0 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Termios TCGETS / TCSETS / TCSETSW / TCSETSF + 36-byte Linux wire round-trip.
    let PtyIoctlResult::Termios(t_default) = env
        .vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcGets)
        .unwrap()
    else {
        panic!("expected Termios");
    };
    assert_eq!(
        Termios::from_linux_bytes(&t_default.to_linux_bytes()),
        t_default
    );
    assert_ne!(t_default.c_lflag & ICANON, 0);

    let mut t_mod = t_default;
    t_mod.c_cc[VERASE] = 0x08;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcSetsW(t_mod))
        .unwrap();
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TcGets)
            .unwrap(),
        PtyIoctlResult::Termios(t_mod)
    );

    // TCSETSF flushes unread input.
    env.vfs
        .write(&env.thread, &env.fds, master0, b"stale\n")
        .unwrap();
    assert!(
        env.vfs
            .ioctl(&env.thread, &env.fds, slave0, FIONREAD, 0)
            .unwrap()
            > 0
    );
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcSetsF(t_default))
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, slave0, FIONREAD, 0)
            .unwrap(),
        0
    );

    // Winsize TIOCGWINSZ / TIOCSWINSZ + 8-byte wire round-trip.
    let ws = Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 960,
        ws_ypixel: 640,
    };
    assert_eq!(Winsize::from_linux_bytes(&ws.to_linux_bytes()), ws);
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TiocSWinsz(ws))
        .unwrap();
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TiocGWinsz)
            .unwrap(),
        PtyIoctlResult::Winsize(ws)
    );

    // TIOCSPGRP / TIOCGPGRP via scalar ioctl.
    env.vfs
        .ioctl(&env.thread, &env.fds, slave0, TIOCSPGRP, 1234)
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, master0, TIOCGPGRP, 0)
            .unwrap(),
        1234
    );

    // Second PTY allocates index 1.
    let master1 = env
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
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, master1, TIOCGPTN, 0)
            .unwrap(),
        1
    );
    assert!(env.vfs.stat(&env.thread, env.fs_ctx, b"/dev/pts/1").is_ok());

    // Closing master0 unpublishes /dev/pts/0 immediately; closing slave0 frees index 0.
    env.vfs.close(&env.thread, &env.fds, master0).unwrap();
    assert_eq!(
        env.vfs.stat(&env.thread, env.fs_ctx, b"/dev/pts/0"),
        Err(Errno::ENOENT)
    );
    env.vfs.close(&env.thread, &env.fds, slave0).unwrap();
    env.vfs.close(&env.thread, &env.fds, master1).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

#[test]
fn pty_canonical_raw_opost_isig_winch_hup_and_dev_tty() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // /dev/tty with no controlling TTY -> ENXIO.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/tty",
            OpenFlags::RDWR,
            0
        ),
        Err(Errno::ENXIO)
    );

    let master = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Grab pty_id for /dev/tty ctty binding.
    let pty_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), master)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    env.vfs
        .set_controlling_tty(env.fs_ctx, Some(pty_id))
        .unwrap();
    let ctty_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/tty",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Canonical mode: VERASE (0x7f), ICRNL (\r -> \n), ECHO + ECHOE + OPOST|ONLCR.
    env.vfs
        .write(&env.thread, &env.fds, master, b"helx\x7flo\r")
        .unwrap();
    let mut sbuf = [0u8; 64];
    let sn = env
        .vfs
        .read(&env.thread, &env.fds, ctty_fd, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn], b"hello\n");

    let mut mbuf = [0u8; 64];
    let mn = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn], b"helx\x08 \x08lo\r\n");

    // VKILL (0x15 ^U) kills edit line; VEOF (0x04 ^D) flushes partial line then yields 0-byte EOF.
    env.vfs
        .write(&env.thread, &env.fds, master, b"trash\x15abc\x04\x04")
        .unwrap();
    let sn1 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn1], b"abc");
    let sn2 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(sn2, 0); // VEOF on empty line -> 0-byte EOF while PTY stays open!
    // Drain echo from master.
    let _ = env.vfs.read(&env.thread, &env.fds, master, &mut mbuf);

    // ECHONL without ECHO: echoes only \r\n on newline.
    let mut t_noecho = Termios::default();
    t_noecho.c_lflag &= !ECHO;
    t_noecho.c_lflag |= ECHONL;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_noecho))
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, master, b"secret\n")
        .unwrap();
    let sn3 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn3], b"secret\n");
    let mn3 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn3], b"\r\n");

    // OPOST | ONLCR on slave -> master output.
    env.vfs
        .write(&env.thread, &env.fds, slave, b"row1\nrow2\n")
        .unwrap();
    let mn4 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn4], b"row1\r\nrow2\r\n");

    // Disable OPOST -> raw \n.
    let mut t_noopost = Termios::default();
    t_noopost.c_oflag &= !OPOST;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_noopost))
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, slave, b"raw\n")
        .unwrap();
    let mn5 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn5], b"raw\n");

    // ISIG (Ctrl-C -> SIGINT, Ctrl-\ -> SIGQUIT, Ctrl-Z -> SIGTSTP) + TIOCSWINSZ -> SIGWINCH!
    env.vfs
        .pty_ioctl(
            &env.thread,
            &env.fds,
            slave,
            PtyIoctl::TcSets(Termios::default()),
        )
        .unwrap();
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TiocSPgrp(77))
        .unwrap();

    let sp_sig = env.spawn_task();
    let sink = Arc::new(RecordingSignalSink {
        events: Mutex::new(Vec::new()),
        tasks: Arc::clone(&env.tasks),
        target_task: Some(sp_sig.task),
    });
    env.vfs
        .pty_registry()
        .set_signal_sink(Some(Arc::clone(&sink) as Arc<dyn PtySignalSink>));

    env.vfs
        .write(&env.thread, &env.fds, master, b"partial\x03\x1c\x1a")
        .unwrap();
    env.vfs
        .pty_ioctl(
            &env.thread,
            &env.fds,
            master,
            PtyIoctl::TiocSWinsz(Winsize {
                ws_row: 50,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
        )
        .unwrap();

    let got_sigs: Vec<(i32, i32)> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|e| (e.pgrp, e.signo))
        .collect();
    assert_eq!(
        got_sigs,
        vec![(77, SIGINT), (77, SIGQUIT), (77, SIGTSTP), (77, SIGWINCH)]
    );
    // Input flushed on ISIG (NOFLSH unset).
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, slave, &mut sbuf),
        Err(Errno::EAGAIN)
    );

    // Raw mode (!ICANON) respecting VMIN = 3 with blocking slave reader.
    let mut t_raw = Termios::default();
    t_raw.make_raw();
    t_raw.c_cc[VMIN] = 3;
    t_raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_raw))
        .unwrap();

    let (raw_task, raw_owner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let raw_reader = thread::spawn(move || {
        let mut reg = domain.register();
        let mut b = [0u8; 8];
        let n = vfs
            .read_blocking(&fds, slave, &mut b, &raw_owner, &mut reg)
            .unwrap();
        b[..n].to_vec()
    });
    wait_until_blocked(&env.tasks, raw_task);
    // 2 bytes < VMIN(3): still blocked!
    env.vfs.write(&env.thread, &env.fds, master, b"ab").unwrap();
    thread::sleep(Duration::from_millis(10));
    assert!(env.tasks.waiters().is_in_interruptible_wait(raw_task));
    // 3rd byte satisfies VMIN(3): wakes immediately without newline!
    env.vfs.write(&env.thread, &env.fds, master, b"c").unwrap();
    assert_eq!(raw_reader.join().unwrap(), b"abc");

    // Master close -> emits SIGHUP, slave sees POLLHUP and EOF, slave write returns EIO!
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert!(
        sink.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.pgrp == 77 && e.signo == SIGHUP)
    );
    assert!(
        env.vfs
            .poll_readiness(&env.thread, &env.fds, slave)
            .unwrap()
            .contains(PollEvents::HUP)
    );
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, slave, &mut sbuf)
            .unwrap(),
        0
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, slave, b"x"),
        Err(Errno::EIO)
    );

    env.vfs.close(&env.thread, &env.fds, ctty_fd).unwrap();
    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.pty_registry().set_signal_sink(None);

    // Slave close -> master sees POLLHUP and EOF!
    let m2 = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, m2, TIOCSPTLCK, 0)
        .unwrap();
    // Before any slave opens, master must NOT report POLLHUP!
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, m2)
            .unwrap()
            .contains(PollEvents::HUP)
    );
    let s2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, s2, b"bye").unwrap();
    env.vfs.close(&env.thread, &env.fds, s2).unwrap();
    let pm = env.vfs.poll_readiness(&env.thread, &env.fds, m2).unwrap();
    assert!(pm.contains(PollEvents::IN) && pm.contains(PollEvents::HUP));
    let mn_bye = env.vfs.read(&env.thread, &env.fds, m2, &mut mbuf).unwrap();
    assert_eq!(&mbuf[..mn_bye], b"bye");
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, m2, &mut mbuf),
        Err(Errno::EIO)
    );
    env.vfs.close(&env.thread, &env.fds, m2).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

// ===========================================================================
// 3. Package F8 (Part 1): eventfd
// ===========================================================================

#[test]
fn eventfd_counter_semaphore_nonblock_and_overflow_blocking() {
    let env = TestEnv::new();

    // Invalid flags rejected.
    assert_eq!(
        env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0x100),
        Err(Errno::EINVAL)
    );

    // Standard accumulation mode + EFD_NONBLOCK + EFD_CLOEXEC.
    let efd = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 2, EFD_NONBLOCK | EFD_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(efd).unwrap(), FD_CLOEXEC);

    // Reject < 8 bytes and u64::MAX.
    let mut short = [0u8; 4];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut short),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, efd, &short),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &u64::MAX.to_le_bytes()),
        Err(Errno::EINVAL)
    );

    // Accumulate 2 + 5 + 10 = 17, then read resets to 0.
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &5u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &10u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, efd).unwrap(),
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
    );
    let mut buf = [0u8; 8];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), 17);
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, efd).unwrap(),
        PollEvents::OUT | PollEvents::WRNORM
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut buf),
        Err(Errno::EAGAIN)
    );
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();

    // Semaphore mode (EFD_SEMAPHORE).
    let sem = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 3, EFD_SEMAPHORE | EFD_NONBLOCK)
        .unwrap();
    for _ in 0..3 {
        assert_eq!(
            env.vfs.read(&env.thread, &env.fds, sem, &mut buf).unwrap(),
            8
        );
        assert_eq!(u64::from_le_bytes(buf), 1);
    }
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, sem, &mut buf),
        Err(Errno::EAGAIN)
    );
    env.vfs.close(&env.thread, &env.fds, sem).unwrap();

    // Overflow blocking: fill to u64::MAX - 2, then blocking write(5) waits until reader drains!
    let blk = env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0).unwrap();
    let near_max = u64::MAX - 2;
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, blk, &near_max.to_le_bytes())
            .unwrap(),
        8
    );
    // Write of 1 succeeds -> counter reaches u64::MAX - 1 -> POLLOUT clears!
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, blk, &1u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, blk).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let writer = thread::spawn(move || {
        let mut reg = domain.register();
        vfs.write_blocking(&fds, blk, &5u64.to_le_bytes(), &wowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, wtask);

    // Reading resets counter to 0 and wakes blocked writer!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, blk, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), u64::MAX - 1);
    assert_eq!(writer.join().unwrap(), 8);

    // Final read observes the writer's 5!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, blk, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), 5);

    env.vfs.close(&env.thread, &env.fds, blk).unwrap();
    assert_eq!(env.vfs.eventfd_store().active_count(), 0);
}

// ===========================================================================
// 4. Package F8 (Part 2): poll / select & epoll
// ===========================================================================

/// After a restore the sandbox clock is behind the host's; a relative timeout armed on
/// it must still wait its full length in `poll` and `epoll_wait`.
#[test]
fn poll_and_epoll_wait_time_out_on_the_rebased_clock() {
    let mut env = TestEnv::new();
    let rebase = env.tasks.clock_rebase();
    let behind = 100_000_000u64;
    if let Some(short) = (2 * behind).checked_sub(rebase.now_nanos(ClockId::Monotonic)) {
        thread::sleep(Duration::from_nanos(short));
    }
    rebase.set_offsets(ClockOffsets {
        monotonic_offset_ns: -(behind as i64),
        ..rebase.offsets()
    });
    let (rfd, _wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let sp = env.spawn_task();
    let timeout = Duration::from_millis(50);

    let mut entries = [PollFd {
        fd: rfd as i32,
        events: EPOLLIN as u16,
        revents: 0,
    }];
    let start = Instant::now();
    let dl = rebase.deadline_after(ClockId::Monotonic, timeout.as_nanos() as u64);
    let res = env
        .vfs
        .poll_fds(&env.fds, &mut entries, Some(dl), &sp.owner, &mut env.thread)
        .unwrap();
    assert_eq!(res, PollOutcome::TimedOut);
    assert!(start.elapsed() >= timeout, "poll: {:?}", start.elapsed());

    let mut out = [EpollEvent::default(); 1];
    let start = Instant::now();
    let dl = rebase.deadline_after(ClockId::Monotonic, timeout.as_nanos() as u64);
    let res = env
        .vfs
        .epoll_wait(&env.fds, ep, &mut out, Some(dl), &sp.owner, &mut env.thread)
        .unwrap();
    assert_eq!(res, EpollWaitOutcome::TimedOut);
    assert!(
        start.elapsed() >= timeout,
        "epoll_wait: {:?}",
        start.elapsed()
    );
}

#[test]
fn poll_and_select_blocking_timeout_interrupt_and_raii_cleanup() {
    let mut env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let efd = env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0).unwrap();

    let pipe_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    let efd_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), efd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    let pipe_wq = env.vfs.pipe_store().get(pipe_id).unwrap().read_wait_queue();
    let efd_wq = env.vfs.eventfd_store().get(efd_id).unwrap().wait_queue();

    let main_sp = env.spawn_task();

    // 1. Negative fd ignored, closed fd reports POLLNVAL.
    let mut entries = [
        PollFd {
            fd: -1,
            events: EPOLLIN as u16,
            revents: 99,
        },
        PollFd {
            fd: 999,
            events: EPOLLIN as u16,
            revents: 0,
        },
    ];
    let out = env
        .vfs
        .poll_fds(
            &env.fds,
            &mut entries,
            None,
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(out, PollOutcome::Ready(1));
    assert_eq!(entries[0].revents, 0);
    assert_eq!(entries[1].revents, PollEvents::NVAL.bits() as u16);

    // 2. Timeout with RAII zero leaked wait entries.
    let mut wait_entries = [
        PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        },
        PollFd {
            fd: efd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        },
    ];
    let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 15_000_000); // 15 ms
    let res = env
        .vfs
        .poll_fds(
            &env.fds,
            &mut wait_entries,
            Some(dl),
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(res, PollOutcome::TimedOut);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));
    assert_eq!(env.tasks.wait_table().queue_len(efd_wq), Some(0));

    // 3. Blocking poll woken by eventfd write from another thread!
    let (ptask, powner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [
            PollFd {
                fd: rfd as i32,
                events: EPOLLIN as u16,
                revents: 0,
            },
            PollFd {
                fd: efd as i32,
                events: EPOLLIN as u16,
                revents: 0,
            },
        ];
        let outcome = vfs
            .poll_fds(&fds, &mut pfds, None, &powner, &mut reg)
            .unwrap();
        (outcome, pfds)
    });
    wait_until_blocked(&env.tasks, ptask);
    env.vfs
        .write(&env.thread, &env.fds, efd, &1u64.to_le_bytes())
        .unwrap();
    let (outcome, pfds) = poller.join().unwrap();
    assert_eq!(outcome, PollOutcome::Ready(1));
    assert_eq!(pfds[0].revents, 0);
    assert_eq!(pfds[1].revents, EPOLLIN as u16);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));
    assert_eq!(env.tasks.wait_table().queue_len(efd_wq), Some(0));

    // 4. Signal and stop interruption on poll_fds -> zero leaked wait entries!
    let mut b8 = [0u8; 8];
    env.vfs.read(&env.thread, &env.fds, efd, &mut b8).unwrap();

    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let sig_poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        }];
        vfs.poll_fds(&fds, &mut pfds, None, &sowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, stask);
    env.tasks
        .queue_task_signal(stask, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(sig_poller.join().unwrap(), PollOutcome::InterruptedBySignal);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    let (ktask, kowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let stop_poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        }];
        vfs.poll_fds(&fds, &mut pfds, None, &kowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, ktask);
    env.tasks.request_task_stop(ktask);
    assert_eq!(stop_poller.join().unwrap(), PollOutcome::InterruptedByStop);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    // 5. select_fds helper + EBADF on closed fd.
    env.vfs.write(&env.thread, &env.fds, wfd, b"hi").unwrap();
    let sel = env
        .vfs
        .select_fds(
            &env.fds,
            &[rfd, efd],
            &[wfd],
            &[],
            None,
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(sel.read_fds, vec![rfd]);
    assert_eq!(sel.write_fds, vec![wfd]);
    assert_eq!(
        env.vfs.select_fds(
            &env.fds,
            &[999],
            &[],
            &[],
            None,
            &main_sp.owner,
            &mut env.thread,
        ),
        Err(Errno::EBADF)
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();
}

#[test]
fn epoll_lt_et_oneshot_hup_err_and_ctl_validation() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    assert_eq!(
        env.vfs.epoll_create1(&env.thread, &env.fds, 0x1234),
        Err(Errno::EINVAL)
    );
    let ep = env
        .vfs
        .epoll_create1(&env.thread, &env.fds, EPOLL_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(ep).unwrap(), FD_CLOEXEC);

    // Regular file rejected with EPERM; self-add rejected with EINVAL.
    let reg_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/regular.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            reg_fd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1
            }),
        ),
        Err(Errno::EPERM)
    );
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            ep,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1
            }),
        ),
        Err(Errno::EINVAL)
    );

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    // Level-triggered ADD + duplicate EEXIST.
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 101,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 101,
            }),
        ),
        Err(Errno::EEXIST)
    );

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 4];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Write 8 bytes -> LT fires repeatedly until drained!
    env.vfs
        .write(&env.thread, &env.fds, wfd, b"12345678")
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 101
        }
    );

    // Read only 4 bytes -> LT STILL fires!
    let mut buf4 = [0u8; 4];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut buf4).unwrap(),
        4
    );
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );

    // Switch to Edge-Triggered (EPOLLET) while 4 bytes remain -> fires ONCE on MOD, then NOT again!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 202,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 202
        }
    );
    // Second wait with unread bytes still in pipe -> TimedOut!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    // New write creates a new edge -> fires once!
    env.vfs.write(&env.thread, &env.fds, wfd, b"9").unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // EPOLLONESHOT: fires once, stays disabled even after new writes until MOD re-arms!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLONESHOT,
                data: 303,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 303);
    // Even writing more data must NOT re-trigger disabled ONESHOT item!
    env.vfs.write(&env.thread, &env.fds, wfd, b"more").unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    // Re-arm via MOD -> fires immediately!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLONESHOT,
                data: 304,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 304);

    // Unconditional EPOLLHUP even when events mask is 0!
    let mut drain = [0u8; 64];
    let _ = env.vfs.read(&env.thread, &env.fds, rfd, &mut drain);
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: 0,
                data: 404,
            }),
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLHUP,
            data: 404
        }
    );

    // Unconditional EPOLLERR on write end when reader closes.
    let (r2, w2) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(&env.thread, &env.fds, ep, EPOLL_CTL_DEL, rfd, None)
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_ctl(&env.thread, &env.fds, ep, EPOLL_CTL_DEL, rfd, None),
        Err(Errno::ENOENT)
    );
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            w2,
            Some(EpollEvent {
                events: 0,
                data: 505,
            }),
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLERR,
            data: 505
        }
    );

    env.vfs.close(&env.thread, &env.fds, reg_fd).unwrap();
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

#[test]
fn epoll_multithreaded_deferred_wakeups_strict_lock_order() {
    let env = TestEnv::new();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let efd = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 0, EFD_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            efd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 2,
            }),
        )
        .unwrap();

    let iterations = 64usize;
    let barrier = Arc::new(Barrier::new(3));

    // Producer 1: pipe writer (`PipeOrSocket 120 -> WaitQueue 150 -> DeferredList -> EpollReady 130`).
    let b1 = Arc::clone(&barrier);
    let d1 = Arc::clone(&env.domain);
    let v1 = Arc::clone(&env.vfs);
    let f1 = Arc::clone(&env.fds);
    let t_pipe = thread::spawn(move || {
        let reg = d1.register();
        b1.wait();
        for _ in 0..iterations {
            assert_eq!(v1.write(&reg, &f1, wfd, b"p").unwrap(), 1);
            thread::yield_now();
        }
    });

    // Producer 2: eventfd writer.
    let b2 = Arc::clone(&barrier);
    let d2 = Arc::clone(&env.domain);
    let v2 = Arc::clone(&env.vfs);
    let f2 = Arc::clone(&env.fds);
    let t_efd = thread::spawn(move || {
        let reg = d2.register();
        b2.wait();
        for _ in 0..iterations {
            assert_eq!(v2.write(&reg, &f2, efd, &1u64.to_le_bytes()).unwrap(), 8);
            thread::yield_now();
        }
    });

    // Consumer: epoll_wait in blocking loop until all bytes + counter increments observed.
    let mut creg = env.domain.register();
    let csp = env
        .tasks
        .spawn_init_process(&creg, TaskHandleSet::default())
        .unwrap();
    barrier.wait();

    let mut pipe_total = 0usize;
    let mut efd_total = 0u64;
    let mut events = [EpollEvent::default(); 4];
    let mut pbuf = [0u8; 64];
    let mut ebuf = [0u8; 8];

    while pipe_total < iterations || efd_total < iterations as u64 {
        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
        match env
            .vfs
            .epoll_wait(&env.fds, ep, &mut events, Some(dl), &csp.owner, &mut creg)
            .unwrap()
        {
            EpollWaitOutcome::Ready(n) => {
                for ev in &events[..n] {
                    if ev.data == 1 {
                        while let Ok(k) = env.vfs.read(&creg, &env.fds, rfd, &mut pbuf) {
                            if k == 0 {
                                break;
                            }
                            pipe_total += k;
                        }
                    } else if ev.data == 2 {
                        while let Ok(8) = env.vfs.read(&creg, &env.fds, efd, &mut ebuf) {
                            efd_total += u64::from_le_bytes(ebuf);
                        }
                    }
                }
            }
            other => panic!("unexpected epoll_wait outcome: {other:?}"),
        }
    }

    t_pipe.join().unwrap();
    t_efd.join().unwrap();
    assert_eq!(pipe_total, iterations);
    assert_eq!(efd_total, iterations as u64);

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

#[test]
fn epoll_nested_depth_5_eloop_cycle_detection_and_propagation() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    // Create ep0 -> ep1 -> ep2 -> ep3 -> ep4 -> ep5 (depth 5, legal!).
    let mut eps = Vec::new();
    for _ in 0..7 {
        eps.push(env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap());
    }
    for i in 0..5 {
        env.vfs
            .epoll_ctl(
                &env.thread,
                &env.fds,
                eps[i],
                EPOLL_CTL_ADD,
                eps[i + 1],
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: (i + 1) as u64,
                }),
            )
            .unwrap();
    }

    // Adding ep6 under ep5 (depth 6 > 5) -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            eps[6],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 6
            }),
        ),
        Err(Errno::ELOOP)
    );
    // Adding ep6 ABOVE ep0 (also depth 6 > 5) -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[6],
            EPOLL_CTL_ADD,
            eps[0],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 99
            }),
        ),
        Err(Errno::ELOOP)
    );
    // Cycle: ep5 -> ep0 -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            eps[0],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0
            }),
        ),
        Err(Errno::ELOOP)
    );

    // Attach pipe to deepest ep5 and block a worker on ep0 -> writing pipe wakes ep0!
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 777,
            }),
        )
        .unwrap();

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let ep0 = eps[0];
    let waiter = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep0, &mut ev, None, &wowner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, wtask);

    env.vfs.write(&env.thread, &env.fds, wfd, b"Z").unwrap();
    let (res, ev0) = waiter.join().unwrap();
    assert_eq!(res, EpollWaitOutcome::Ready(1));
    assert_eq!(
        ev0,
        EpollEvent {
            events: EPOLLIN,
            data: 1
        }
    );

    // Drain pipe -> nested ep0 immediately reports TimedOut (no stale false-positive)!
    let mut b1 = [0u8; 1];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut b1).unwrap(),
        1
    );
    let mut ev = [EpollEvent::default(); 2];
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep0, &mut ev, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    for e in eps {
        env.vfs.close(&env.thread, &env.fds, e).unwrap();
    }
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

#[test]
fn epoll_sandbox_epoch_clone_rescan_hazard_a_f9_3() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 9001,
            }),
        )
        .unwrap();

    env.vfs
        .write(&env.thread, &env.fds, wfd, b"abcdefgh")
        .unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 2];
    // Consume the initial EPOLLET edge while leaving 4 bytes unread in the pipe.
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let mut partial = [0u8; 4];
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, rfd, &mut partial)
            .unwrap(),
        4
    );
    // Without clone bump, EPOLLET does NOT re-fire.
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Simulate M3 sandbox clone: advance WaitTable's sandbox_epoch!
    let new_epoch = env.vfs.wait_table().bump_sandbox_epoch();
    assert!(new_epoch >= 2);

    // Next epoll_wait MUST rescan all interests and immediately observe the ready pipe!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 9001
        }
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

#[test]
fn epoll_closed_fd_auto_cleanup_and_attr_notifier_integration() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), ep)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };

    // 1. Auto-cleanup only when the LAST FD to a monitored FileDescription closes (dup stays alive).
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let rfd_dup = env.vfs.dup(&env.thread, &env.fds, rfd).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 42,
            }),
        )
        .unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 1);

    // Close original rfd while rfd_dup keeps FileDescription alive -> epoll still watches it!
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 1);
    env.vfs.write(&env.thread, &env.fds, wfd, b"!").unwrap();
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 2];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 42);

    // Now close rfd_dup (final ref drops) -> auto-removed cleanly!
    env.vfs.close(&env.thread, &env.fds, rfd_dup).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 0);
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();

    // 2. AttrNotifier-backed EventCounterAttr integrated with epoll!
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/run", 0o755)
        .unwrap();
    let attr_tree = AttrTree::new(
        Arc::clone(&env.domain),
        &env.thread,
        "rvisorfs",
        Arc::clone(env.vfs.attr_store()),
    )
    .unwrap();
    let counter = EventCounterAttr::new("cloned");
    attr_tree
        .add_file(&env.thread, b"events", Arc::clone(&counter) as _)
        .unwrap();
    env.vfs
        .mount_at(
            &env.thread,
            env.fs_ctx,
            b"/run",
            attr_tree.filesystem(),
            MountFlags::EMPTY,
        )
        .unwrap();

    let ev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/run/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            ev_fd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 88,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    counter.bump();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 88);

    env.vfs.close(&env.thread, &env.fds, ev_fd).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 0);
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

// ===========================================================================
// 5. Package W1: tmpfs & devfs
// ===========================================================================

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

#[test]
fn pipe_setpipe_sz_wakes_blocked_atomic_writer_and_emfile_rollback() {
    let env = TestEnv::new();

    // 1. EMFILE rollback on create_pipe leaves zero open FDs and zero leaked pipes!
    let tiny_fds = FdTable::new(1);
    assert_eq!(
        env.vfs.create_pipe(&env.thread, &tiny_fds, 0),
        Err(Errno::EMFILE)
    );
    assert_eq!(tiny_fds.open_count(), 0);
    assert_eq!(env.vfs.pipe_store().active_count(), 0);

    // 2. Growing pipe capacity via F_SETPIPE_SZ wakes an atomic PIPE_BUF writer blocked
    // on a partially-filled 4096-byte pipe!
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 4096)
            .unwrap(),
        4096
    );
    // Write 1000 bytes -> 3096 bytes free (< PIPE_BUF), NOT full, yet atomic 4096-byte write blocks!
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, &[0x55u8; 1000])
            .unwrap(),
        1000
    );

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let writer = thread::spawn(move || {
        let mut reg = domain.register();
        vfs.write_blocking(&fds, wfd, &[0x66u8; PIPE_BUF], &wowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, wtask);

    // Growing capacity 4096 -> 8192 frees 4096+ bytes and wakes the blocked writer!
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, rfd, 8192)
            .unwrap(),
        8192
    );
    assert_eq!(writer.join().unwrap(), PIPE_BUF);
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        1000 + PIPE_BUF as u64
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn epoll_small_output_buffer_round_robin_and_interruptible_wait() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    let (r1, w1) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let (r2, w2) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r1,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 11,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r2,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 22,
            }),
        )
        .unwrap();

    // Make BOTH pipes ready, then harvest with out.len() == 1 -> neither event is lost!
    env.vfs.write(&env.thread, &env.fds, w1, b"a").unwrap();
    env.vfs.write(&env.thread, &env.fds, w2, b"b").unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let first = one[0].data;
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let second = one[0].data;
    assert_ne!(first, second);
    assert!((first == 11 && second == 22) || (first == 22 && second == 11));
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Signal and stop interruption on blocking epoll_wait.
    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let sig_w = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        vfs.epoll_wait(&fds, ep, &mut ev, None, &sowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, stask);
    env.tasks
        .queue_task_signal(stask, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(sig_w.join().unwrap(), EpollWaitOutcome::InterruptedBySignal);

    let (ktask, kowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let stop_w = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        vfs.epoll_wait(&fds, ep, &mut ev, None, &kowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, ktask);
    env.tasks.request_task_stop(ktask);
    assert_eq!(stop_w.join().unwrap(), EpollWaitOutcome::InterruptedByStop);

    env.vfs.close(&env.thread, &env.fds, r1).unwrap();
    env.vfs.close(&env.thread, &env.fds, w1).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

#[test]
fn epoll_watching_pty_master_and_slave_deferred_wakeups() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let ep_slave = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_master = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_slave,
            EPOLL_CTL_ADD,
            slave,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_master,
            EPOLL_CTL_ADD,
            master,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 2,
            }),
        )
        .unwrap();

    // Worker sleeps on ep_slave; main thread sends canonical line on master -> deferred wakeup!
    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let w_slave = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep_slave, &mut ev, None, &sowner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, stask);
    env.vfs
        .write(&env.thread, &env.fds, master, b"cmd\r")
        .unwrap();
    let (res, ev0) = w_slave.join().unwrap();
    assert_eq!(res, EpollWaitOutcome::Ready(1));
    assert_eq!(
        ev0,
        EpollEvent {
            events: EPOLLIN,
            data: 1
        }
    );

    // Drain slave & master echo, then verify master close wakes ep_slave with EPOLLHUP!
    let mut b = [0u8; 32];
    let _ = env.vfs.read(&env.thread, &env.fds, slave, &mut b).unwrap();
    let _ = env.vfs.read(&env.thread, &env.fds, master, &mut b).unwrap();

    let (htask, howner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let w_hup = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep_slave, &mut ev, None, &howner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, htask);
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    let (res_hup, ev_hup) = w_hup.join().unwrap();
    assert_eq!(res_hup, EpollWaitOutcome::Ready(1));
    assert_ne!(ev_hup.events & EPOLLHUP, 0);

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_master).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

// ===========================================================================
// 6. Audit Regression Tests (PR #148 findings 1..6)
// ===========================================================================

#[test]
fn audit_1_epoll_lt_round_robin_no_starvation_and_concurrent_waiters() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    // Part A: Two ready level-triggered pipes polled with `out.len() == 1` must alternate
    // in fair round-robin order (zero starvation).
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (r1, w1) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let (r2, w2) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r1,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 101,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r2,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 202,
            }),
        )
        .unwrap();

    env.vfs.write(&env.thread, &env.fds, w1, b"x").unwrap();
    env.vfs.write(&env.thread, &env.fds, w2, b"y").unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    let mut seen = Vec::new();
    for _ in 0..6 {
        assert_eq!(
            env.vfs
                .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
                .unwrap(),
            EpollWaitOutcome::Ready(1)
        );
        seen.push(one[0].data);
    }
    assert_eq!(seen, vec![101, 202, 101, 202, 101, 202]);

    env.vfs.close(&env.thread, &env.fds, r1).unwrap();
    env.vfs.close(&env.thread, &env.fds, w1).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();

    // Part B: Two concurrent `epoll_wait` sleepers sharing one `epfd` with overflow ready
    // events (`out.len() == 1`, two ET pipes made ready) must BOTH wake with zero hangs!
    let ep2 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (r3, w3) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let (r4, w4) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            r3,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 301,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            r4,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 302,
            }),
        )
        .unwrap();

    for _round in 0..20 {
        let (t1, o1) = env.spawn_worker_task();
        let (t2, o2) = env.spawn_worker_task();

        let d1 = Arc::clone(&env.domain);
        let v1 = Arc::clone(&env.vfs);
        let f1 = Arc::clone(&env.fds);
        let h1 = thread::spawn(move || {
            let mut reg = d1.register();
            let mut ev = [EpollEvent::default(); 1];
            let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
            let res = v1
                .epoll_wait(&f1, ep2, &mut ev, Some(dl), &o1, &mut reg)
                .unwrap();
            (res, ev[0].data)
        });

        let d2 = Arc::clone(&env.domain);
        let v2 = Arc::clone(&env.vfs);
        let f2 = Arc::clone(&env.fds);
        let h2 = thread::spawn(move || {
            let mut reg = d2.register();
            let mut ev = [EpollEvent::default(); 1];
            let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
            let res = v2
                .epoll_wait(&f2, ep2, &mut ev, Some(dl), &o2, &mut reg)
                .unwrap();
            (res, ev[0].data)
        });

        wait_until_blocked(&env.tasks, t1);
        wait_until_blocked(&env.tasks, t2);

        env.vfs.write(&env.thread, &env.fds, w3, b"a").unwrap();
        env.vfs.write(&env.thread, &env.fds, w4, b"b").unwrap();

        let (res1, data1) = h1.join().unwrap();
        let (res2, data2) = h2.join().unwrap();
        assert_eq!(res1, EpollWaitOutcome::Ready(1));
        assert_eq!(res2, EpollWaitOutcome::Ready(1));
        let mut pair = vec![data1, data2];
        pair.sort_unstable();
        assert_eq!(pair, vec![301, 302]);

        let mut b = [0u8; 8];
        let _ = env.vfs.read(&env.thread, &env.fds, r3, &mut b);
        let _ = env.vfs.read(&env.thread, &env.fds, r4, &mut b);
    }

    // Part C: Nested parent epoll woken when inner epoll re-queues overflow ready item.
    let ep_outer = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_outer,
            EPOLL_CTL_ADD,
            ep2,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 999,
            }),
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, w3, b"1").unwrap();
    env.vfs.write(&env.thread, &env.fds, w4, b"2").unwrap();
    // Consume initial ET event on ep_outer.
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_outer,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    // Harvest only 1 of 2 ready items on ep2 -> Phase 3 re-queues the 2nd and notifies ep_outer!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep2, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_outer,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(one[0].data, 999);

    env.vfs.close(&env.thread, &env.fds, ep_outer).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep2).unwrap();
    env.vfs.close(&env.thread, &env.fds, r3).unwrap();
    env.vfs.close(&env.thread, &env.fds, w3).unwrap();
    env.vfs.close(&env.thread, &env.fds, r4).unwrap();
    env.vfs.close(&env.thread, &env.fds, w4).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

#[test]
fn audit_2_pty_devpts_index_recycling_no_aba_unlink_stress() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // 4 worker threads x 50 iterations each racing open_ptmx, open(/dev/pts/<n>), and
    // simultaneous master+slave close across a barrier to expose any ABA unlink window.
    let workers = 4usize;
    let iters = 50usize;
    let mut handles = Vec::new();
    for _ in 0..workers {
        let domain = Arc::clone(&env.domain);
        let vfs = Arc::clone(&env.vfs);
        let fds = Arc::clone(&env.fds);
        let fs_ctx = env.fs_ctx;
        handles.push(thread::spawn(move || {
            let reg = domain.register();
            for _ in 0..iters {
                let master = vfs
                    .open(&reg, fs_ctx, &fds, b"/dev/ptmx", OpenFlags::RDWR, 0)
                    .unwrap();
                let idx = vfs.ioctl(&reg, &fds, master, TIOCGPTN, 0).unwrap();
                vfs.ioctl(&reg, &fds, master, TIOCSPTLCK, 0).unwrap();

                let path = format!("/dev/pts/{idx}");
                // MUST NEVER fail with ENOENT due to stale unpublish_pts_node from a previous PTY!
                let slave = vfs
                    .open(&reg, fs_ctx, &fds, path.as_bytes(), OpenFlags::RDWR, 0)
                    .unwrap_or_else(|e| {
                        panic!("recycled /dev/pts/{idx} vanished under concurrent close: {e:?}")
                    });

                // Race master close and slave close concurrently on two threads!
                let bar = Arc::new(Barrier::new(2));
                let bar_s = Arc::clone(&bar);
                let dom_s = Arc::clone(&domain);
                let vfs_s = Arc::clone(&vfs);
                let fds_s = Arc::clone(&fds);
                let slave_closer = thread::spawn(move || {
                    let sreg = dom_s.register();
                    bar_s.wait();
                    vfs_s.close(&sreg, &fds_s, slave).unwrap();
                });

                bar.wait();
                vfs.close(&reg, &fds, master).unwrap();
                slave_closer.join().unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

#[test]
fn audit_3_pty_raw_vmin_gt_dst_len_wakes_reader() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Raw mode with VMIN = 10, blocking reader with dst.len() = 4 (< VMIN!).
    let mut raw = Termios::default();
    raw.make_raw();
    raw.c_cc[VMIN] = 10;
    raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(raw))
        .unwrap();

    let (rtask, rowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader = thread::spawn(move || {
        let mut reg = domain.register();
        let mut dst = [0u8; 4];
        let n = vfs
            .read_blocking(&fds, slave, &mut dst, &rowner, &mut reg)
            .unwrap();
        dst[..n].to_vec()
    });
    wait_until_blocked(&env.tasks, rtask);

    // Master writes 3 bytes -> still < dst.len() (4), reader remains blocked and poll_readiness
    // does NOT falsely report POLLIN (3 < VMIN=10).
    env.vfs
        .write(&env.thread, &env.fds, master, b"123")
        .unwrap();
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, slave)
            .unwrap()
            .contains(PollEvents::IN)
    );
    thread::sleep(Duration::from_millis(10));
    assert!(env.tasks.waiters().is_in_interruptible_wait(rtask));

    // Master writes 4th byte -> satisfies vmin.min(dst.len()) = 4 -> reader MUST wake and return Ok(4)!
    env.vfs.write(&env.thread, &env.fds, master, b"4").unwrap();
    assert_eq!(reader.join().unwrap(), b"1234");

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

#[test]
fn audit_4_epoll_concurrent_ctl_add_del_no_leak_or_graph_corruption() {
    let env = TestEnv::new();
    let ep_outer = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_inner = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    let ep_outer_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), ep_outer)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    let pipe_wq = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        env.vfs.pipe_store().get(id).unwrap().read_wait_queue()
    };

    // Hammer concurrent ADD and DEL on both a pipe FD and a nested epoll FD.
    let bar = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&bar);
    let d1 = Arc::clone(&env.domain);
    let v1 = Arc::clone(&env.vfs);
    let f1 = Arc::clone(&env.fds);
    let adder = thread::spawn(move || {
        let reg = d1.register();
        b1.wait();
        for i in 0..200u64 {
            let _ = v1.epoll_ctl(
                &reg,
                &f1,
                ep_outer,
                EPOLL_CTL_ADD,
                rfd,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: i,
                }),
            );
            let _ = v1.epoll_ctl(
                &reg,
                &f1,
                ep_outer,
                EPOLL_CTL_ADD,
                ep_inner,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: i,
                }),
            );
        }
    });

    let b2 = Arc::clone(&bar);
    let d2 = Arc::clone(&env.domain);
    let v2 = Arc::clone(&env.vfs);
    let f2 = Arc::clone(&env.fds);
    let deleter = thread::spawn(move || {
        let reg = d2.register();
        b2.wait();
        for _ in 0..200 {
            let _ = v2.epoll_ctl(&reg, &f2, ep_outer, EPOLL_CTL_DEL, rfd, None);
            let _ = v2.epoll_ctl(&reg, &f2, ep_outer, EPOLL_CTL_DEL, ep_inner, None);
        }
    });

    adder.join().unwrap();
    deleter.join().unwrap();

    // Clean up any final registered entry and verify zero leaked wait entries or graph edges!
    let _ = env
        .vfs
        .epoll_ctl(&env.thread, &env.fds, ep_outer, EPOLL_CTL_DEL, rfd, None);
    let _ = env.vfs.epoll_ctl(
        &env.thread,
        &env.fds,
        ep_outer,
        EPOLL_CTL_DEL,
        ep_inner,
        None,
    );

    assert_eq!(env.vfs.epoll_registry().interest_count(ep_outer_id), 0);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    // Graph must still cleanly allow reversing direction (`ep_inner -> ep_outer`) if edge was
    // properly cleaned up!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_inner,
            EPOLL_CTL_ADD,
            ep_outer,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_inner).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_outer).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

#[test]
fn audit_5_pty_raw_nonblock_vmin_zero_returns_eagain() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave_nb = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let slave_blk = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let mut raw = Termios::default();
    raw.make_raw();
    raw.c_cc[VMIN] = 0;
    raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave_nb, PtyIoctl::TcSets(raw))
        .unwrap();

    let mut buf = [0u8; 8];
    // Linux `n_tty_read`: O_NONBLOCK with empty buffer + master open returns EAGAIN even when VMIN == 0!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, slave_nb, &mut buf),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs
            .read_blocking(&env.fds, slave_nb, &mut buf, &sp.owner, &mut env.thread),
        Err(Errno::EAGAIN)
    );

    // Blocking FD with VMIN == 0, VTIME == 0 returns Ok(0) immediately!
    assert_eq!(
        env.vfs
            .read_blocking(&env.fds, slave_blk, &mut buf, &sp.owner, &mut env.thread)
            .unwrap(),
        0
    );

    // Once master closes, O_NONBLOCK slave read returns Ok(0) (EOF).
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, slave_nb, &mut buf)
            .unwrap(),
        0
    );

    env.vfs.close(&env.thread, &env.fds, slave_nb).unwrap();
    env.vfs.close(&env.thread, &env.fds, slave_blk).unwrap();
}

#[test]
fn audit_6_minor_select_hup_write_isig_same_len_and_epoll_poll_readiness() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // 1. select_fds with write-only hung-up PTY slave reports it in write_fds (never empty bitset).
    let master = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // 2. ISIG flush + new line of identical length in one master write still sets
    // `produced_slave_input = true` and wakes blocked readers!
    env.vfs
        .write(&env.thread, &env.fds, master, b"old\n")
        .unwrap();
    // Flush "old\n" (4 bytes, 1 record) via ^C and immediately queue "new\n" (4 bytes, 1 record).
    let ep_s = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_s,
            EPOLL_CTL_ADD,
            slave,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 55,
            }),
        )
        .unwrap();
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    // Consume initial ET event for "old\n".
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_s,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    // Write ^C + "new\n": record count stays 1->0->1 and byte count stays 4->0->4, yet ET MUST fire!
    env.vfs
        .write(&env.thread, &env.fds, master, b"\x03new\n")
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_s,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let mut sbuf = [0u8; 16];
    let n = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..n], b"new\n");

    // Close master -> POLLHUP on slave -> select_fds(write_fds = [slave]) reports write_fds = [slave]!
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    let sel = env
        .vfs
        .select_fds(
            &env.fds,
            &[],
            &[slave],
            &[],
            zero_dl,
            &sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(sel.outcome, Some(PollOutcome::Ready(1)));
    assert_eq!(sel.write_fds, vec![slave]);

    // 3. `vfs.poll_readiness(epfd)` verifies live target readiness & prunes drained LT items.
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, wfd, b"k").unwrap();
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ep).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );
    // Deliver LT event (re-queues rfd), then drain rfd -> poll_readiness(ep) must return EMPTY!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut sbuf).unwrap(),
        1
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ep).unwrap(),
        PollEvents::EMPTY
    );

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_s).unwrap();
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

/// Custom char-device kind used by the per-open hook / guest-memory ioctl seam tests.
#[derive(Default)]
struct SeamDevOps {
    opens: AtomicUsize,
    flushes: Mutex<Vec<(u64, u64)>>,
    releases: Mutex<Vec<(u64, u64)>>,
    aborts: Mutex<Vec<(u64, u64)>>,
    /// What `SEAM_PIN_IOCTL` got from `pin_fd`.
    pinned: Mutex<Vec<Result<CallerFile, Errno>>>,
    /// Held by a test to keep `SEAM_PIN_IOCTL` inside the call after it pinned.
    mid_call: Mutex<()>,
}

const SEAM_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 7);
const SEAM_NODE_OK: u64 = 5;
const SEAM_NODE_DENIED: u64 = 6;
const SEAM_IOCTL: u64 = 0xC008_4601;
/// Pins the descriptor whose number is the `u32` at `arg`.
const SEAM_PIN_IOCTL: u64 = 0xC004_4602;

impl FileOps for SeamDevOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        if inode_backend_id == SEAM_NODE_DENIED {
            return Err(Errno::ENXIO);
        }
        let n = self.opens.fetch_add(1, Ordering::AcqRel) as u64;
        Ok((100 + n, inode_backend_id))
    }

    fn ioctl_with_memory(
        &self,
        ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        if cmd == SEAM_PIN_IOCTL {
            let mut fd = [0u8; 4];
            mem.copy_in(arg, &mut fd)?;
            let file = mem.pin_fd(u32::from_le_bytes(fd));
            self.pinned.lock().unwrap().push(file);
            drop(self.mid_call.lock().unwrap());
            return file.map(|_| 0);
        }
        if cmd != SEAM_IOCTL {
            return Err(Errno::ENOTTY);
        }
        let mut word = [0u8; 8];
        mem.copy_in(arg, &mut word)?;
        let out = u64::from_le_bytes(word) ^ ctx.backend_id;
        mem.copy_out(arg, &out.to_le_bytes())?;
        Ok(ctx.backend_aux)
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, backend_aux: u64) {
        self.aborts.lock().unwrap().push((backend_id, backend_aux));
    }

    fn flush(&self, ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        self.flushes
            .lock()
            .unwrap()
            .push((ctx.backend_id, ctx.backend_aux));
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.releases
            .lock()
            .unwrap()
            .push((ctx.backend_id, ctx.backend_aux));
    }
}

/// Thread-scoped host that fails every region allocation, so the first
/// `FileDescription` row (lazily backed) cannot be allocated.
struct NoAllocHost;

impl Host for NoAllocHost {
    fn page_size(&self) -> usize {
        test_host().page_size()
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::OutOfMemory)
    }

    fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::OutOfMemory)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        test_host().map_readonly_private(source_id, offset, len)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        test_host().release_region(region)
    }

    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        test_host().discard_pages(region, page_offset, page_count)
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        test_host().dirty_pages(region, page_offset, page_count, bitmap_out)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        test_host().fill_random(buf)
    }

    fn monotonic_nanos(&self) -> u64 {
        test_host().monotonic_nanos()
    }

    fn boottime_nanos(&self) -> u64 {
        test_host().boottime_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        test_host().realtime_nanos()
    }

    fn write_console(&self, bytes: &[u8]) {
        test_host().write_console(bytes)
    }
}

struct FlatGuestMemory {
    base: u64,
    bytes: Mutex<Vec<u8>>,
}

impl GuestMemoryIo for FlatGuestMemory {
    fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
        let off = addr.checked_sub(self.base).ok_or(Errno::EFAULT)? as usize;
        let bytes = self.bytes.lock().unwrap();
        let src = bytes.get(off..off + dst.len()).ok_or(Errno::EFAULT)?;
        dst.copy_from_slice(src);
        Ok(())
    }

    fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
        let off = addr.checked_sub(self.base).ok_or(Errno::EFAULT)? as usize;
        let mut bytes = self.bytes.lock().unwrap();
        let dst = bytes.get_mut(off..off + src.len()).ok_or(Errno::EFAULT)?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

#[test]
fn devfs_custom_char_dev_open_hook_guest_memory_ioctl_and_release() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    for (name, tag) in [
        (&b"seam"[..], SEAM_NODE_OK),
        (b"seam-denied", SEAM_NODE_DENIED),
    ] {
        let spec = CreateInodeSpec::char_dev(0o666, makedev(240, tag as u32), SEAM_KIND, tag);
        fs.create_entry(&env.thread, fs.root_dentry(), name, &spec, false)
            .unwrap();
    }

    let mem = FlatGuestMemory {
        base: 0x1000,
        bytes: Mutex::new(vec![0u8; 64]),
    };

    // A file description that cannot be allocated undoes the hook's open.
    {
        static NO_ALLOC: NoAllocHost = NoAllocHost;
        let _scoped = enter_scoped_host(&NO_ALLOC);
        assert!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/dev/seam",
                    OpenFlags::RDWR,
                    0
                )
                .is_err()
        );
    }
    assert_eq!(*ops.aborts.lock().unwrap(), vec![(100, SEAM_NODE_OK)]);
    assert!(ops.releases.lock().unwrap().is_empty());

    // Each open gets its own per-open backend id; the inode tag lands in backend_aux.
    let fd_a = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fd_b = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 3);

    mem.copy_out(0x1008, &0xF0u64.to_le_bytes()).unwrap();
    let ret = env
        .vfs
        .ioctl_with_memory(&mut env.thread, &env.fds, fd_b, SEAM_IOCTL, 0x1008, &mem)
        .unwrap();
    assert_eq!(ret, SEAM_NODE_OK);
    let mut word = [0u8; 8];
    mem.copy_in(0x1008, &mut word).unwrap();
    assert_eq!(u64::from_le_bytes(word), 0xF0 ^ 102);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, fd_b, SEAM_IOCTL, 0x9000, &mem),
        Err(Errno::EFAULT)
    );

    // Hook errors fail the open; O_PATH opens never reach the hook and cannot ioctl.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam-denied",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::ENXIO)
    );
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 3);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, path_fd, SEAM_IOCTL, 0x1008, &mem),
        Err(Errno::EBADF)
    );

    // Built-in kinds keep their scalar `ioctl` behaviour through the memory-aware path.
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
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, null_fd, SEAM_IOCTL, 0x1008, &mem),
        Err(Errno::ENOTTY)
    );

    for fd in [fd_a, fd_b, null_fd, path_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
    let mut released = ops.releases.lock().unwrap().clone();
    released.sort_unstable();
    assert_eq!(released, vec![(101, SEAM_NODE_OK), (102, SEAM_NODE_OK)]);
    let mut flushed = ops.flushes.lock().unwrap().clone();
    flushed.sort_unstable();
    assert_eq!(flushed, vec![(101, SEAM_NODE_OK), (102, SEAM_NODE_OK)]);
}

#[test]
fn devfs_custom_char_dev_ioctl_pins_caller_descriptors_until_it_returns() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(240, 5), SEAM_KIND, SEAM_NODE_OK);
    fs.create_entry(&env.thread, fs.root_dentry(), b"seam", &spec, false)
        .unwrap();
    let mem = FlatGuestMemory {
        base: 0x1000,
        bytes: Mutex::new(vec![0u8; 16]),
    };

    let dev = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let other = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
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
    // Descriptor numbers are not open order: `other` is reached through a dup.
    let other_dup = env.vfs.dup(&env.thread, &env.fds, other).unwrap();
    env.vfs.close(&env.thread, &env.fds, other).unwrap();

    let seam = |backend_id, flags| CallerFile {
        kind: SEAM_KIND,
        flags,
        backend_id,
        backend_aux: SEAM_NODE_OK,
    };
    let mut pin = |on: u32, named: u32| {
        mem.copy_out(0x1000, &named.to_le_bytes()).unwrap();
        let ret =
            env.vfs
                .ioctl_with_memory(&mut env.thread, &env.fds, on, SEAM_PIN_IOCTL, 0x1000, &mem);
        (ret, ops.pinned.lock().unwrap().pop().unwrap())
    };
    assert_eq!(pin(dev, other_dup), (Ok(0), Ok(seam(101, OpenFlags::RDWR))));
    assert_eq!(pin(dev, dev), (Ok(0), Ok(seam(100, OpenFlags::RDWR))));
    // An `O_PATH` descriptor never went through `on_open`: `pin_fd` refuses it, as `fget`.
    assert_eq!(pin(dev, path_fd), (Err(Errno::EBADF), Err(Errno::EBADF)));
    assert_eq!(pin(dev, null_fd).1.unwrap().kind, FileKind::CHAR_DEV);
    for closed in [other, 9999] {
        assert_eq!(pin(dev, closed), (Err(Errno::EBADF), Err(Errno::EBADF)));
    }
    assert!(ops.releases.lock().unwrap().is_empty());

    // Closing the named descriptor while the ioctl runs does not release its file;
    // the release comes when the ioctl returns.
    let held = ops.mid_call.lock().unwrap();
    mem.copy_out(0x1000, &other_dup.to_le_bytes()).unwrap();
    thread::scope(|s| {
        let call = s.spawn(|| {
            let mut thread = env.domain.register();
            env.vfs
                .ioctl_with_memory(&mut thread, &env.fds, dev, SEAM_PIN_IOCTL, 0x1000, &mem)
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while ops.pinned.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "ioctl never reached pin_fd");
            thread::sleep(Duration::from_millis(1));
        }
        env.vfs.close(&env.thread, &env.fds, other_dup).unwrap();
        assert!(ops.releases.lock().unwrap().is_empty());
        drop(held);
        assert_eq!(call.join().unwrap(), Ok(0));
    });
    assert_eq!(*ops.releases.lock().unwrap(), vec![(101, SEAM_NODE_OK)]);

    for fd in [dev, path_fd, null_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
}

#[test]
fn o_path_close_skips_flush_and_release_for_custom_chardev_and_devpts() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // Part A: custom character device never sees `on_open`, `flush`, or `release` for `O_PATH`.
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(240, 5), SEAM_KIND, SEAM_NODE_OK);
    fs.create_entry(&env.thread, fs.root_dentry(), b"seam", &spec, false)
        .unwrap();

    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, path_fd).unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 0);
    assert!(ops.flushes.lock().unwrap().is_empty());
    assert!(ops.releases.lock().unwrap().is_empty());

    // Part B: `/dev/pts/N` opened & closed with `O_PATH` must NOT make master report `POLLHUP`.
    let master_fd = env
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
    env.vfs
        .ioctl(&env.thread, &env.fds, master_fd, TIOCSPTLCK, 0)
        .unwrap();
    let pty_idx = env
        .vfs
        .ioctl(&env.thread, &env.fds, master_fd, TIOCGPTN, 0)
        .unwrap();
    let slave_path = format!("/dev/pts/{pty_idx}");

    // O_PATH open + close before any real slave open must not trigger POLLHUP.
    let slave_path_fd_1 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs
        .close(&env.thread, &env.fds, slave_path_fd_1)
        .unwrap();
    let ev_before = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(
        !ev_before.contains(PollEvents::HUP),
        "O_PATH open+close on /dev/pts/{pty_idx} triggered POLLHUP on master: {ev_before:?}"
    );

    // O_PATH open + close alongside a live slave open must also not trigger POLLHUP.
    let slave_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let slave_path_fd_2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs
        .close(&env.thread, &env.fds, slave_path_fd_2)
        .unwrap();
    let ev_with_slave = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(
        !ev_with_slave.contains(PollEvents::HUP),
        "O_PATH close while slave open triggered POLLHUP: {ev_with_slave:?}"
    );

    // Closing the real slave fd now triggers POLLHUP as expected.
    env.vfs.close(&env.thread, &env.fds, slave_fd).unwrap();
    let ev_after = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(ev_after.contains(PollEvents::HUP));
    env.vfs.close(&env.thread, &env.fds, master_fd).unwrap();
}

#[test]
fn file_ops_registry_refuses_duplicate_registration_and_product_kinds_are_listed() {
    let env = TestEnv::new();
    let ops_a = Arc::new(SeamDevOps::default());
    let ops_b = Arc::new(SeamDevOps::default());

    assert_eq!(
        env.vfs
            .try_register_file_ops(SEAM_KIND, Arc::clone(&ops_a) as Arc<dyn FileOps>),
        Ok(())
    );
    assert_eq!(
        env.vfs
            .try_register_file_ops(SEAM_KIND, Arc::clone(&ops_b) as Arc<dyn FileOps>),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        env.vfs
            .try_register_file_ops(FileKind::REGULAR, Arc::clone(&ops_b) as Arc<dyn FileOps>),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        env.vfs.try_register_file_ops(
            FileKind::from_raw(MAX_FILE_KINDS as u16),
            Arc::clone(&ops_b) as Arc<dyn FileOps>,
        ),
        Err(Errno::EINVAL)
    );

    // Panicking `register_file_ops` also refuses duplicate slots loudly.
    let vfs = Arc::clone(&env.vfs);
    let dup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        vfs.register_file_ops(SEAM_KIND, ops_b as Arc<dyn FileOps>);
    }));
    assert!(dup.is_err(), "duplicate register_file_ops must panic");

    // Product custom kinds are listed in `FileKind::ALL_PRODUCT_KINDS`.
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::CONSOLE));
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::GPU_NVIDIA));
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::GPU_DXG));
}

#[test]
fn devfs_unregistered_custom_kind_open_returns_enxio_except_o_path() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let unreg_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 9);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(241, 0), unreg_kind, 42);
    fs.create_entry(&env.thread, fs.root_dentry(), b"unreg", &spec, false)
        .unwrap();

    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::ENXIO)
    );
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENXIO)
    );

    // `O_PATH` open of an unregistered custom kind still succeeds and closes cleanly.
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, path_fd).unwrap();
}

#[test]
fn blocking_device_ioctl_offline_bracket_does_not_stall_stw_or_reclamation() {
    use std::sync::Condvar;

    struct Gate {
        state: Mutex<bool>,
        cv: Condvar,
    }
    impl Gate {
        fn new() -> Self {
            Self {
                state: Mutex::new(false),
                cv: Condvar::new(),
            }
        }
        fn open(&self) {
            *self.state.lock().unwrap() = true;
            self.cv.notify_all();
        }
        fn wait(&self) {
            let mut g = self.state.lock().unwrap();
            while !*g {
                g = self.cv.wait(g).unwrap();
            }
        }
    }
    struct OpenOnDrop<'a>(&'a Gate);
    impl Drop for OpenOnDrop<'_> {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    struct BlockingOfflineDevOps {
        entered: Arc<Gate>,
        release: Arc<Gate>,
        releases: Mutex<Vec<u64>>,
    }

    impl FileOps for BlockingOfflineDevOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn on_open(
            &self,
            _thread: &RegisteredThread,
            inode_backend_id: u64,
            _flags: OpenFlags,
        ) -> Result<(u64, u64), Errno> {
            Ok((inode_backend_id, 0))
        }
        fn release(&self, ctx: &FileOpContext<'_>) {
            self.releases.lock().unwrap().push(ctx.backend_id);
        }
        fn ioctl_with_memory(
            &self,
            _ctx: &IoctlFileContext<'_>,
            _cmd: u64,
            arg: u64,
            mem: &dyn GuestMemoryIo,
        ) -> Result<u64, Errno> {
            // Pin an embedded caller fd while online before entering the offline wait.
            let mut fd_bytes = [0u8; 4];
            mem.copy_in(arg, &mut fd_bytes)?;
            let pinned = mem.pin_fd(u32::from_le_bytes(fd_bytes))?;
            // Bracket the blocking host round trip offline (asserts held_lock_count() == 0).
            let tag = mem.while_offline(|| {
                assert_eq!(held_lock_count(), 0);
                self.entered.open();
                self.release.wait();
                pinned.backend_id
            });
            mem.copy_out(arg, &(tag as u32).to_le_bytes())?;
            Ok(tag)
        }
    }

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let entered = Arc::new(Gate::new());
    let release = Arc::new(Gate::new());
    let ops = Arc::new(BlockingOfflineDevOps {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        releases: Mutex::new(Vec::new()),
    });
    let dev_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 8);
    env.vfs
        .register_file_ops(dev_kind, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    fs.create_entry(
        &env.thread,
        fs.root_dentry(),
        b"blkdev0",
        &CreateInodeSpec::char_dev(0o666, makedev(242, 0), dev_kind, 77),
        false,
    )
    .unwrap();
    fs.create_entry(
        &env.thread,
        fs.root_dentry(),
        b"blkdev1",
        &CreateInodeSpec::char_dev(0o666, makedev(242, 1), dev_kind, 88),
        false,
    )
    .unwrap();

    let dev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/blkdev0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let embedded_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/blkdev1",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let mem = FlatGuestMemory {
        base: 0x2000,
        bytes: Mutex::new(embedded_fd.to_le_bytes().to_vec()),
    };
    let stw = StopTheWorldCoordinator::new();

    thread::scope(|s| {
        let _unblock_on_panic = OpenOnDrop(&release);
        let worker = s.spawn(|| {
            let mut wt = env.domain.register();
            let res = env
                .vfs
                .ioctl_with_memory(&mut wt, &env.fds, dev_fd, SEAM_IOCTL, 0x2000, &mem);
            assert!(wt.is_online(), "thread must return online after ioctl");
            res
        });

        // Wait until the worker is blocked inside `mem.while_offline(...)`.
        entered.wait();

        // 1. Quiescence sees the ioctl thread as offline immediately.
        assert!(
            env.domain
                .wait_all_parked_or_offline(Some(&env.thread), Duration::from_secs(2)),
            "offline device ioctl must not block wait_all_parked_or_offline"
        );

        // 2. Epoch reclamation advances without stalling on the blocked ioctl thread.
        let retire_epoch = env.domain.capture_retire_epoch();
        env.thread.synchronize(retire_epoch);
        assert!(
            env.domain.safe_epoch() >= retire_epoch,
            "epoch must advance while device ioctl is offline"
        );

        // 3. Concurrent StopTheWorldCoordinator::stop_the_world completes without stalling.
        let guard = stw
            .stop_the_world(&env.tasks, &env.domain, Duration::from_secs(2), |_| {})
            .expect("stop_the_world must not stall on an offline device ioctl");
        assert!(stw.is_world_stopped());
        guard.resume();

        // 4. Closing the embedded fd while the ioctl is offline does not release it early.
        env.vfs.close(&env.thread, &env.fds, embedded_fd).unwrap();
        assert!(ops.releases.lock().unwrap().is_empty());

        // Unblock the ioctl and verify completion + deferred release of embedded_fd.
        release.open();
        assert_eq!(worker.join().unwrap(), Ok(88));
    });

    assert_eq!(*ops.releases.lock().unwrap(), vec![88]);
    let mut out = [0u8; 4];
    mem.copy_in(0x2000, &mut out).unwrap();
    assert_eq!(u32::from_le_bytes(out), 88);

    env.vfs.close(&env.thread, &env.fds, dev_fd).unwrap();
    assert_eq!(*ops.releases.lock().unwrap(), vec![88, 77]);
}

const MAP_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 8);

/// Grants every `mmap` of its file the device named by the open's `backend_id`.
struct MapDevOps;

impl FileOps for MapDevOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn mmap(&self, ctx: &FileOpContext<'_>, req: &MmapRequest) -> Result<DeviceMapping, Errno> {
        Ok(DeviceMapping {
            device_id: ctx.backend_id as u32,
            offset: req.offset,
            cache_mode: CacheMode::Uncached,
            path: None,
            io: None,
            hold: Arc::new(()),
        })
    }
}

#[test]
fn devfs_custom_char_dev_mmap_hook_defaults_to_enodev() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::new(SeamDevOps::default()));
    env.vfs.register_file_ops(MAP_KIND, Arc::new(MapDevOps));
    let fs = devfs.filesystem();
    for (name, kind) in [(&b"seam"[..], SEAM_KIND), (b"mapdev", MAP_KIND)] {
        let spec = CreateInodeSpec::char_dev(0o666, makedev(241, 9), kind, SEAM_NODE_OK);
        fs.create_entry(&env.thread, fs.root_dentry(), name, &spec, false)
            .unwrap();
    }
    let open = |path: &[u8], flags| {
        env.vfs
            .open(&env.thread, env.fs_ctx, &env.fds, path, flags, 0)
            .unwrap()
    };
    let req = MmapRequest {
        addr: 0,
        len: 8192,
        prot: 3,
        flags: 1,
        offset: 4096,
        page_size: 4096,
    };
    let mmap = |fd| env.vfs.mmap_device(&env.thread, &env.fds, fd, &req);

    let mapdev = open(b"/dev/mapdev", OpenFlags::RDWR);
    let map = mmap(mapdev).unwrap();
    assert_eq!((map.device_id, map.offset), (SEAM_NODE_OK as u32, 4096));
    // A device that does not name itself is named by its file's path.
    assert_eq!(map.path.as_deref(), Some("/dev/mapdev"));
    let seam = open(b"/dev/seam", OpenFlags::RDWR);
    assert_eq!(mmap(seam).unwrap_err(), Errno::ENODEV);
    let null_fd = open(b"/dev/null", OpenFlags::RDWR);
    assert_eq!(mmap(null_fd).unwrap_err(), Errno::ENODEV);
    let path_fd = open(b"/dev/mapdev", OpenFlags::PATH);
    assert_eq!(mmap(path_fd).unwrap_err(), Errno::EBADF);
    assert_eq!(mmap(999).unwrap_err(), Errno::EBADF);
    for fd in [mapdev, seam, null_fd, path_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
}
