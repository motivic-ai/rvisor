#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! `DataFile` driven through the VFS without a guest: errors, readiness, and the wait queue
//! a blocked `poll`/`epoll` (and, in the syscall layer, a blocked `read`) sleeps on.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::{FsContext, Task};
use rvisor_kernel_fs::{
    EPOLL_CTL_ADD, EPOLLIN, EpollEvent, EpollWaitOutcome, FdTable, MemFs, MountFlags, OpenFlags,
    PollEvents, PollFd, PollOutcome, S_IFCHR, S_IFMT, SeekFrom, Vfs,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost};
use rvisor_kernel_table::{Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{ClockId, Deadline, TaskHandleSet, TaskTables};
use rvisor_warden_data::{DATA_FILE_DIR, DATA_FILE_PATH, DataFile, MAX_CONNS, RX_BUF};

const ECONNREFUSED: Errno = Errno(111);
const ECONNRESET: Errno = Errno(104);
const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-datafile-vfs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host() {
    static HOST: OnceLock<&'static LinuxHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::with_registry(Arc::new(
            BackingRegistry::new(),
        ))));
        let _ = init_host(host);
        host
    });
}

struct Env {
    domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    thread: RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    file: Arc<DataFile>,
}

impl Env {
    fn new(sock: &Path) -> Self {
        host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        let thread = domain.register();
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let file = DataFile::install(&vfs, &thread, fs_ctx, DATA_FILE_DIR, sock).unwrap();
        Self {
            domain,
            tasks,
            vfs,
            _root: root,
            thread,
            fs_ctx,
            fds: FdTable::with_default_limit(),
            file,
        }
    }

    fn try_open(&self, flags: OpenFlags) -> Result<u32, Errno> {
        let (t, fds) = (&self.thread, &self.fds);
        self.vfs.open(t, self.fs_ctx, fds, DATA_FILE_PATH, flags, 0)
    }

    fn open(&self) -> u32 {
        self.try_open(OpenFlags::RDWR).unwrap()
    }

    fn read(&self, fd: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.vfs.read(&self.thread, &self.fds, fd, buf)
    }

    fn write(&self, fd: u32, data: &[u8]) -> Result<usize, Errno> {
        self.vfs.write(&self.thread, &self.fds, fd, data)
    }

    fn ready(&self, fd: u32) -> PollEvents {
        self.vfs
            .poll_readiness(&self.thread, &self.fds, fd)
            .unwrap()
    }

    fn wait_ready(&self, fd: u32, want: PollEvents) {
        let deadline = Instant::now() + WAIT;
        while !self.ready(fd).contains(want) {
            assert!(Instant::now() < deadline, "{want:?} never reported");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether reclamation still moves within [`WAIT`]: with a thread asleep online it stops
    /// after one step. A waiter is online for a moment after it is marked as waiting.
    fn epoch_advances(&mut self) -> bool {
        let first = self.thread.quiesce_and_advance();
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self.thread.quiesce_and_advance() > first + 1 {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.fs_ctx);
    }
}

/// A task blocked in `wait` on `fd`, on its own registered thread.
struct Waiter<T> {
    task: Handle<Task>,
    result: thread::JoinHandle<T>,
}

fn spawn_waiter<T: Send + 'static>(
    env: &Env,
    wait: impl FnOnce(&Vfs, &FdTable, &PrivateOwner<Task>, &mut RegisteredThread) -> T + Send + 'static,
) -> Waiter<T> {
    let (domain, tasks) = (Arc::clone(&env.domain), Arc::clone(&env.tasks));
    let (vfs, fds) = (Arc::clone(&env.vfs), Arc::clone(&env.fds));
    let (tx, rx) = mpsc::channel();
    let result = thread::spawn(move || {
        let mut reg = domain.register();
        let spawned = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap();
        tx.send(spawned.task).unwrap();
        let out = wait(&vfs, &fds, &spawned.owner, &mut reg);
        tasks.exit_task(spawned.owner, 0, &reg);
        out
    });
    let task = rx.recv_timeout(WAIT).unwrap();
    let deadline = Instant::now() + WAIT;
    while !env.tasks.waiters().is_in_interruptible_wait(task) {
        assert!(Instant::now() < deadline, "waiter never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    Waiter { task, result }
}

/// Join `h`, failing instead of hanging if it does not finish within [`WAIT`].
fn join<T>(h: thread::JoinHandle<T>) -> T {
    let deadline = Instant::now() + WAIT;
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "thread never finished");
        thread::sleep(Duration::from_millis(1));
    }
    h.join().unwrap()
}

fn after_ms(ms: u64) -> Deadline {
    let now = ClockId::Monotonic.now_nanos();
    Deadline::new(ClockId::Monotonic, now + ms * 1_000_000)
}

fn poll_in(fd: u32) -> [PollFd; 1] {
    [PollFd {
        fd: fd as i32,
        events: PollEvents::IN.bits() as u16,
        revents: 0,
    }]
}

fn accept(listener: &UnixListener) -> UnixStream {
    let (s, _) = listener.accept().unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    s
}

#[test]
fn open_fails_when_server_is_down() {
    let dir = TempDir::new();
    let env = Env::new(&dir.0.join("absent.sock"));
    assert_eq!(env.try_open(OpenFlags::RDWR), Err(Errno::ENOENT));
    assert_eq!(env.file.open_count(), 0);

    let path = dir.0.join("closed.sock");
    drop(UnixListener::bind(&path).unwrap());
    let env = Env::new(&path);
    assert_eq!(env.try_open(OpenFlags::RDWR), Err(ECONNREFUSED));
    assert_eq!(env.file.open_count(), 0);
}

#[test]
fn o_path_open_makes_no_connection_and_does_no_io() {
    let dir = TempDir::new();
    let env = Env::new(&dir.0.join("absent.sock"));
    let fd = env.try_open(OpenFlags::PATH).unwrap();
    assert_eq!(env.file.open_count(), 0);
    assert_eq!(env.read(fd, &mut [0u8; 4]), Err(Errno::EBADF));
    assert_eq!(env.write(fd, b"x"), Err(Errno::EBADF));
}

#[test]
fn server_closing_mid_reply_gives_partial_bytes_then_eof_then_epipe() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let mut s = accept(&listener);
        let mut req = [0u8; 24];
        s.read_exact(&mut req).unwrap();
        s.write_all(&req[..10]).unwrap();
        req
    });

    let env = Env::new(&path);
    let fd = env.open();
    let req: Vec<u8> = (0..24).collect();
    assert_eq!(env.write(fd, &req), Ok(24));
    assert_eq!(join(server), req.as_slice());

    env.wait_ready(fd, PollEvents::IN | PollEvents::HUP);
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        let n = env.read(fd, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got, &req[..10]);
    assert!(env.ready(fd).contains(PollEvents::IN | PollEvents::HUP));

    let mut err = Ok(0);
    for _ in 0..2 {
        err = env.write(fd, &req);
    }
    assert!(
        matches!(err, Err(Errno::EPIPE) | Err(ECONNRESET)),
        "{err:?}"
    );
    assert_eq!(env.file.open_count(), 1);
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(env.file.open_count(), 0);
}

#[test]
fn read_is_eagain_until_the_reply_and_a_blocked_poll_is_woken_offline() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let mut env = Env::new(&path);
    let fd = env.open();

    let mut buf = [0u8; 16];
    assert_eq!(env.read(fd, &mut buf), Err(Errno::EAGAIN));
    assert_eq!(env.ready(fd), PollEvents::OUT);
    assert_eq!(env.write(fd, b"ping"), Ok(4));
    let mut server = accept(&listener);
    let mut req = [0u8; 4];
    server.read_exact(&mut req).unwrap();
    assert_eq!(&req, b"ping");

    let waiter = spawn_waiter(&env, move |vfs, fds, owner, reg| {
        let mut pfds = poll_in(fd);
        let out = vfs.poll_fds(fds, &mut pfds, None, owner, reg);
        (out, pfds[0].revents)
    });
    assert!(env.epoch_advances(), "blocked poll holds reclamation back");
    assert!(env.tasks.waiters().is_in_interruptible_wait(waiter.task));

    server.write_all(b"pong").unwrap();
    let (out, revents) = join(waiter.result);
    assert_eq!(out, Ok(PollOutcome::Ready(1)));
    assert_eq!(revents, PollEvents::IN.bits() as u16);
    assert_eq!(env.read(fd, &mut buf), Ok(4));
    assert_eq!(&buf[..4], b"pong");
    assert_eq!(env.read(fd, &mut buf), Err(Errno::EAGAIN));
    assert_eq!(env.ready(fd), PollEvents::OUT);
}

#[test]
fn nonblocking_write_is_short_then_eagain_while_the_server_does_not_read() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.try_open(OpenFlags::RDWR | OpenFlags::NONBLOCK).unwrap();

    let chunk = [0u8; 64 * 1024];
    let mut sent = 0;
    loop {
        match env.write(fd, &chunk) {
            Ok(n) => sent += n,
            Err(e) => break assert_eq!(e, Errno::EAGAIN),
        }
    }
    assert!(!env.ready(fd).contains(PollEvents::OUT));

    let mut server = accept(&listener);
    server.read_exact(&mut vec![0u8; sent]).unwrap();
    env.wait_ready(fd, PollEvents::OUT);
    assert_eq!(env.write(fd, b"x"), Ok(1));
}

#[test]
fn blocking_write_returns_what_the_socket_took_and_close_loses_none_of_it() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.open();
    let mut server = accept(&listener);

    let data: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
    let n = env.write(fd, &data).unwrap();
    assert!(0 < n && n < data.len(), "{n}");
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();

    let mut got = Vec::new();
    server.read_to_end(&mut got).unwrap();
    assert_eq!(got.len(), n);
    assert!(got == data[..n], "server got different bytes");
}

fn rss_bytes() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    let kb: usize = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kb * 1024
}

#[test]
fn host_memory_per_connection_stays_bounded_when_the_server_never_reads() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let data = vec![7u8; 4 << 20];
    let before = rss_bytes();
    let mut held = Vec::new();
    for _ in 0..MAX_CONNS {
        let fd = env.open();
        held.push(accept(&listener));
        let n = env.write(fd, &data).unwrap();
        assert!(n < data.len(), "{n}");
    }
    let grown = rss_bytes().saturating_sub(before);
    let bound = MAX_CONNS * RX_BUF + (16 << 20);
    assert!(grown < bound, "RSS grew {grown} B, bound {bound} B");
}

/// The reviewer's race: the reader drains a reply before the wake thread has handled the edge
/// the reply raised. `POLLIN` must not be left set, and a timed `poll` after a drain must wait.
#[test]
fn a_drain_that_beats_the_wake_thread_leaves_no_stale_pollin() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.open();
    let mut server = accept(&listener);

    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (out_tx, out_rx) = mpsc::channel();
    let (domain, tasks) = (Arc::clone(&env.domain), Arc::clone(&env.tasks));
    let (vfs, fds) = (Arc::clone(&env.vfs), Arc::clone(&env.fds));
    let poller = thread::spawn(move || {
        let mut reg = domain.register();
        let spawned = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap();
        while go_rx.recv().is_ok() {
            let mut pfds = poll_in(fd);
            let out = vfs.poll_fds(
                &fds,
                &mut pfds,
                Some(after_ms(30)),
                &spawned.owner,
                &mut reg,
            );
            out_tx.send(out).unwrap();
        }
        tasks.exit_task(spawned.owner, 0, &reg);
    });

    let mut buf = [0u8; 64];
    let mut stale = 0;
    for i in 0..2000 {
        server.write_all(b"pong").unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            match env.read(fd, &mut buf) {
                Ok(4) => break,
                Err(Errno::EAGAIN) => assert!(Instant::now() < deadline, "reply never came"),
                other => panic!("{other:?}"),
            }
        }
        thread::sleep(Duration::from_millis(2));
        if env.ready(fd).contains(PollEvents::IN) {
            stale += 1;
        }
        if i % 200 == 0 {
            go_tx.send(()).unwrap();
            assert_eq!(
                out_rx.recv_timeout(WAIT).unwrap(),
                Ok(PollOutcome::TimedOut)
            );
        }
    }
    drop(go_tx);
    join(poller);
    assert_eq!(stale, 0, "POLLIN left set with nothing queued");
}

#[test]
fn blocked_epoll_wait_is_woken_by_the_reply() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.open();
    let epfd = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let interest = EpollEvent {
        events: EPOLLIN,
        data: 7,
    };
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            epfd,
            EPOLL_CTL_ADD,
            fd,
            Some(interest),
        )
        .unwrap();
    let mut server = accept(&listener);

    let (timed_tx, timed_rx) = mpsc::channel();
    let waiter = spawn_waiter(&env, move |vfs, fds, owner, reg| {
        let mut none = [EpollEvent::default(); 1];
        let timed_out = vfs.epoll_wait(fds, epfd, &mut none, Some(after_ms(20)), owner, reg);
        timed_tx.send(timed_out).unwrap();
        let mut events = [EpollEvent::default(); 1];
        let out = vfs.epoll_wait(fds, epfd, &mut events, None, owner, reg);
        (out, events[0])
    });
    assert_eq!(
        timed_rx.recv_timeout(WAIT).unwrap(),
        Ok(EpollWaitOutcome::TimedOut)
    );
    let deadline = Instant::now() + WAIT;
    while !env.tasks.waiters().is_in_interruptible_wait(waiter.task) {
        assert!(Instant::now() < deadline, "second epoll_wait never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    server.write_all(b"pong").unwrap();
    let (out, event) = join(waiter.result);
    assert_eq!(out, Ok(EpollWaitOutcome::Ready(1)));
    assert_eq!((event.events, event.data), (EPOLLIN, 7));
}

#[test]
fn exact_size_read_of_the_last_bytes_clears_pollin_and_a_timed_poll_waits() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.open();
    let mut server = accept(&listener);

    server.write_all(b"pong").unwrap();
    env.wait_ready(fd, PollEvents::IN);
    let mut buf = [0u8; 4];
    assert_eq!(env.read(fd, &mut buf), Ok(4));
    thread::sleep(Duration::from_millis(50));
    assert_eq!(env.ready(fd), PollEvents::OUT);

    let waiter = spawn_waiter(&env, move |vfs, fds, owner, reg| {
        let mut pfds = poll_in(fd);
        vfs.poll_fds(fds, &mut pfds, Some(after_ms(200)), owner, reg)
    });
    assert_eq!(join(waiter.result), Ok(PollOutcome::TimedOut));

    server.write_all(b"ab").unwrap();
    env.wait_ready(fd, PollEvents::IN);
    assert_eq!(env.read(fd, &mut buf[..1]), Ok(1));
    env.wait_ready(fd, PollEvents::IN);
    assert_eq!(env.read(fd, &mut buf[..1]), Ok(1));
    assert_eq!(&buf[..1], b"b");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(env.ready(fd), PollEvents::OUT);
}

#[test]
fn access_mode_is_enforced() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let ro = env.try_open(OpenFlags::RDONLY).unwrap();
    let wo = env.try_open(OpenFlags::WRONLY).unwrap();
    assert_eq!(env.write(ro, b"x"), Err(Errno::EBADF));
    assert_eq!(env.read(wo, &mut [0u8; 4]), Err(Errno::EBADF));
    assert_eq!(env.read(ro, &mut [0u8; 4]), Err(Errno::EAGAIN));
    assert_eq!(env.write(wo, b"x"), Ok(1));
}

#[test]
fn connections_per_file_are_capped() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fds: Vec<u32> = (0..MAX_CONNS).map(|_| env.open()).collect();
    assert_eq!(env.try_open(OpenFlags::RDWR), Err(Errno::ENFILE));
    assert_eq!(env.file.open_count(), MAX_CONNS);
    env.vfs.close(&env.thread, &env.fds, fds[0]).unwrap();
    assert!(env.try_open(OpenFlags::RDWR).is_ok());
    assert_eq!(env.file.open_count(), MAX_CONNS);
}

#[test]
fn positional_io_is_espipe_and_the_node_is_a_character_device() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let env = Env::new(&path);
    let fd = env.open();
    let (t, fds) = (&env.thread, &env.fds);
    assert_eq!(
        env.vfs.pread(t, fds, fd, 0, &mut [0u8; 4]),
        Err(Errno::ESPIPE)
    );
    assert_eq!(env.vfs.pwrite(t, fds, fd, 0, b"x"), Err(Errno::ESPIPE));
    assert_eq!(
        env.vfs.lseek(t, fds, fd, SeekFrom::Start(0)),
        Err(Errno::ESPIPE)
    );
    let stat = env.vfs.fstat(t, fds, fd).unwrap();
    assert_eq!(stat.mode & S_IFMT, S_IFCHR);
    assert_eq!(env.file.open_count(), 1);
    env.vfs.close(t, fds, fd).unwrap();
    assert_eq!(env.file.open_count(), 0);
}
