//! Guest-visible data file (`/run/rvisor/data`).
//!
//! A character-device node. Each open file description owns one host Unix-socket connection to
//! the data service (`rvisor-infra-data`, `RVDT` v1): guest `write(2)` carries request frames,
//! guest `read(2)` returns reply bytes. The file is a byte pipe: frames are validated by the
//! server, not here. `pread`/`pwrite`/`lseek` fail with `ESPIPE`, as on a socket.
//!
//! No call waits in the host. The socket is non-blocking; `read` and `write` return `EAGAIN`
//! when it is not ready, and the syscall layer then parks the task on the description's wait
//! queue ([`FileOps::wait_queues`]) the way it does for a pipe: offline for quiescence and
//! interruptible by a signal. One `data-file-wake` thread per [`DataFile`] waits on every
//! connection (edge-triggered) and notifies that queue, which serves `poll`, `select` and
//! `epoll` as well.
//!
//! With a non-zero `read_spin`, a blocking `read` first retries the socket for that long before
//! it parks, trading CPU for the host thread wakeups a park costs. Zero parks at once, as a pipe
//! does. The 3-column bench runs both; `BENCHMARKS.md` says what that decided.
//!
//! `open(2)` makes the connection ([`FileOps::on_open`]), so a dead server fails the open
//! (`ENOENT`, `ECONNREFUSED`, or `EAGAIN` when its accept backlog is full).
//!
//! Limit: a parked reader is woken through the wake thread, one host thread hop more than a
//! thread sleeping in `recv` itself.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::UnixStream;
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, WaitQueue};
use rvisor_kernel_fs::{
    CreateInodeSpec, EpollRegistry, FileKind, FileOpContext, FileOps, LookupFlags, OpenFlags,
    PollEvents, Stat, Vfs, makedev,
};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;

/// Default guest directory of the data file.
pub const DATA_FILE_DIR: &[u8] = b"/run/rvisor";
/// Guest path of the data file under the default directory.
pub const DATA_FILE_PATH: &[u8] = b"/run/rvisor/data";
/// [`FileOps`] slot of the data file.
pub const DATA_FILE_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 24);

const NODE_NAME: &[u8] = b"data";
/// Major 240 is the first of Linux's local/experimental character majors.
const NODE_RDEV: u64 = makedev(240, 0);
/// Never a connection id: ids start at 1, and `O_PATH` descriptions carry 0.
const STOP: Token = Token(0);

struct Conn {
    stream: UnixStream,
    queue: Handle<WaitQueue>,
    ready: Mutex<PollEvents>,
}

impl Conn {
    fn ready(&self) -> MutexGuard<'_, PollEvents> {
        self.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One non-blocking host call. It runs under the readiness lock so that the wake thread
    /// cannot set `bit` between the call finding the socket not ready and `bit` being cleared.
    fn io(
        &self,
        bit: PollEvents,
        call: impl FnOnce(&UnixStream) -> io::Result<usize>,
    ) -> Result<usize, Errno> {
        let mut ready = self.ready();
        call(&self.stream).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                ready.0 &= !bit.0;
            }
            errno(&e)
        })
    }
}

fn errno(e: &io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno)
}

struct Shared {
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
    conns: RwLock<HashMap<u64, Arc<Conn>>>,
    next_id: AtomicU64,
    stop: AtomicBool,
}

impl Shared {
    fn conn(&self, id: u64) -> Option<Arc<Conn>> {
        self.conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    fn remove(&self, id: u64, thread: &RegisteredThread) {
        let conn = self
            .conns
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(conn) = conn {
            self.tasks.wait_table().destroy_queue(conn.queue, thread);
        }
    }
}

fn guest_events(event: &mio::event::Event) -> PollEvents {
    let mut ev = PollEvents::EMPTY;
    if event.is_readable() || event.is_read_closed() {
        ev |= PollEvents::IN;
    }
    if event.is_read_closed() {
        ev |= PollEvents::RDHUP;
    }
    if event.is_read_closed() && event.is_write_closed() {
        ev |= PollEvents::HUP;
    }
    if event.is_writable() {
        ev |= PollEvents::OUT;
    }
    if event.is_error() {
        ev |= PollEvents::ERR;
    }
    ev
}

fn wake_loop(mut poll: Poll, shared: &Shared, domain: &Arc<QuiescenceDomain>) {
    let mut thread = domain.register();
    let mut events = Events::with_capacity(64);
    loop {
        let polled = thread.while_offline(|| poll.poll(&mut events, None));
        if shared.stop.load(Ordering::Acquire)
            || polled.is_err_and(|e| e.kind() != io::ErrorKind::Interrupted)
        {
            return;
        }
        for event in &events {
            let Some(conn) = shared.conn(event.token().0 as u64) else {
                continue;
            };
            let ev = guest_events(event);
            *conn.ready() |= ev;
            let mut deferred = DeferredList::new();
            let _ = shared
                .tasks
                .wait_table()
                .notify(conn.queue, ev.bits(), &thread, &mut deferred);
            if !deferred.is_empty() {
                shared.epoll.drain_deferred(&thread, &mut deferred);
            }
        }
    }
}

/// [`FileOps`] of the guest data file; one host connection per open file description.
pub struct DataFile {
    socket: PathBuf,
    read_spin: Duration,
    shared: Arc<Shared>,
    registry: Registry,
    waker: Waker,
    wake_thread: Option<JoinHandle<()>>,
}

impl DataFile {
    /// Create the data file of `vfs`'s sandbox, forwarding to the `rvisor-infra-data` Unix
    /// socket at `socket`, as node `data` in guest directory `dir` (created if missing).
    pub fn install(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        socket: impl Into<PathBuf>,
        read_spin: Duration,
    ) -> Result<Arc<Self>, Errno> {
        let file = Self::new(vfs, socket.into(), read_spin).map_err(|e| errno(&e))?;
        let file = Arc::new(file);
        vfs.register_file_ops(DATA_FILE_KIND, Arc::clone(&file) as Arc<dyn FileOps>);

        let mut prefix = Vec::with_capacity(dir.len());
        for comp in dir.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            prefix.push(b'/');
            prefix.extend_from_slice(comp);
            match vfs.mkdir(thread, fs_ctx, &prefix, 0o755) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
        let at = vfs.lookup_path(thread, fs_ctx, dir, LookupFlags::MUST_BE_DIR)?;
        let spec = CreateInodeSpec::char_dev(0o666, NODE_RDEV, DATA_FILE_KIND, 0);
        let created = vfs
            .mounts()
            .get_fs_for_thread(thread, at.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.create_entry(thread, at.dentry, NODE_NAME, &spec, false));
        vfs.unpin_path(thread, at);
        created?;
        Ok(file)
    }

    fn new(vfs: &Vfs, socket: PathBuf, read_spin: Duration) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = Waker::new(&registry, STOP)?;
        let shared = Arc::new(Shared {
            tasks: Arc::clone(vfs.tasks()),
            epoll: Arc::clone(vfs.epoll_registry()),
            conns: RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            stop: AtomicBool::new(false),
        });
        let bg = Arc::clone(&shared);
        let domain = Arc::clone(vfs.quiescence());
        let wake_thread = thread::Builder::new()
            .name("data-file-wake".into())
            .spawn(move || wake_loop(poll, &bg, &domain))?;
        Ok(Self {
            socket,
            read_spin,
            shared,
            registry,
            waker,
            wake_thread: Some(wake_thread),
        })
    }

    /// Number of open file descriptions holding a host connection.
    pub fn open_count(&self) -> usize {
        self.shared
            .conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn conn(&self, ctx: &FileOpContext<'_>) -> Result<Arc<Conn>, Errno> {
        self.shared.conn(ctx.backend_aux).ok_or(Errno::EBADF)
    }
}

impl Drop for DataFile {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.waker.wake();
        if let Some(thread) = self.wake_thread.take() {
            let _ = thread.join();
        }
    }
}

impl FileOps for DataFile {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let conn = self.conn(ctx)?;
        let spin = !ctx.flags.contains(OpenFlags::NONBLOCK) && !self.read_spin.is_zero();
        let give_up = spin.then(|| Instant::now() + self.read_spin);
        loop {
            match conn.io(PollEvents::IN, |mut s| s.read(buf)) {
                Err(Errno::EAGAIN) if give_up.is_some_and(|t| Instant::now() < t) => {
                    std::hint::spin_loop();
                }
                done => return done,
            }
        }
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        self.conn(ctx)?.io(PollEvents::OUT, |mut s| s.write(data))
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        self.conn(ctx).map_or(PollEvents::ERR, |c| *c.ready())
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        self.conn(ctx)
            .map_or_else(|_| Vec::new(), |c| vec![c.queue])
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
    }

    fn on_open(
        &self,
        thread: &RegisteredThread,
        inode_backend_id: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| errno(&e))?;
        let waits = self.shared.tasks.wait_table();
        let queue = waits.create_queue(thread).map_err(|_| Errno::ENOMEM)?;
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        // Registered and inserted under the write lock: the wake thread looks a token up under
        // the read lock, so it cannot drop the first event of a connection it does not see yet.
        let mut conns = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
        let interest = Interest::READABLE | Interest::WRITABLE;
        if let Err(e) = self
            .registry
            .register(&mut stream, Token(id as usize), interest)
        {
            drop(conns);
            waits.destroy_queue(queue, thread);
            return Err(errno(&e));
        }
        let conn = Conn {
            stream,
            queue,
            ready: Mutex::new(PollEvents::OUT),
        };
        conns.insert(id, Arc::new(conn));
        Ok((inode_backend_id, id))
    }

    fn abort_open(&self, thread: &RegisteredThread, _backend_id: u64, backend_aux: u64) {
        self.shared.remove(backend_aux, thread);
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.shared.remove(ctx.backend_aux, ctx.thread);
    }
}
