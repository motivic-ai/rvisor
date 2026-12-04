//! Guest-visible data file (`/run/rvisor/data`).
//!
//! A character-device node. Each open file description owns one host Unix-socket connection to
//! the data service (`rvisor-infra-data`, `RVDT` v2): guest `write(2)` carries request frames,
//! guest `read(2)` returns reply bytes. `pread`/`pwrite`/`lseek` fail with `ESPIPE`, as on a
//! socket.
//!
//! Scoping:
//! - [`DataFile::install`] / [`DataFile::new`] create an unscoped transparent pipe for trusted
//!   or benchmark setups: frame headers are not parsed on that path.
//! - [`DataFile::install_scoped`] / [`DataFile::new_scoped`] attach a [`super::DataScope`] that
//!   enforces a guest opcode allowlist, pins `CreateOrOpenObject` to one namespace, and isolates
//!   `object_id` and `session_id` access per sandbox before bytes reach the upstream socket.
//!
//! No call waits in the host. The socket is non-blocking; `read` and `write` return `EAGAIN`
//! when it is not ready, and the syscall layer then parks the task on the description's wait
//! queue ([`FileOps::wait_queues`]) the way it does for a pipe: offline for quiescence and
//! interruptible by a signal. One `data-file-wake` thread per [`DataFile`] waits on every
//! connection (edge-triggered) and notifies that queue, which serves `poll`, `select` and
//! `epoll` as well.
//!
//! Reads go through a per-connection buffer of [`RX_BUF`] bytes, filled from the socket under
//! the connection's lock (by the wake thread on an edge, by a read or a readiness query that
//! finds it empty), until the socket would block or the buffer is full. `POLLIN` is "the buffer
//! holds bytes, or the socket reached EOF or an error": a state of the buffer, never a cached
//! edge, so it is exact by construction. A stale edge only makes the wake thread try a fill
//! that finds nothing.
//!
//! A write sends what the socket takes and returns that count; nothing is kept in the host. A
//! blocking `write` larger than the room in the socket therefore returns a short count where
//! Linux would block until it is all sent: `FileOps` has no hook to park the caller between
//! partial writes, and keeping the tail would hold guest bytes in host memory that `close`
//! could lose. Callers loop, as `write_all` does.
//!
//! `open(2)` makes the connection ([`FileOps::on_open`]), so a dead server fails the open
//! (`ENOENT`, `ECONNREFUSED`, or `EAGAIN` when its accept backlog is full). At most
//! [`MAX_CONNS`] descriptions per [`DataFile`] hold a connection; the next open fails with
//! `ENFILE`. Host memory per connection is the receive buffer.
//!
//! Host writes use `write(2)`, which std and mio give no `MSG_NOSIGNAL` for. `SIGPIPE` cannot
//! fire: Rust's runtime sets it to `SIG_IGN` before `main`, and nothing in the warden restores
//! it, so a write to a closed server returns `EPIPE`. A host that sets `SIG_DFL` must not
//! install this file.
//!
//! If the wake thread's poll fails, every connection goes into an error state (`POLLERR`,
//! `EIO`) and every waiter is woken.
//!
//! Limits:
//! - A parked reader is woken through the wake thread, one host thread hop more than a thread
//!   sleeping in `recv` itself, and reply bytes are copied once more, through the buffer.
//! - `POLLOUT` is still a cached edge: a write that fills the socket clears it, but a writable
//!   edge the wake thread handles after that write sets it again, and the next write then
//!   returns `EAGAIN`. Telling free room in the socket without writing needs `SIOCOUTQ`, which
//!   safe std and mio do not offer.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};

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

use super::guardian::LeaseGuardian;
use super::scope::{ConnFilter, DataScope, ScopeState, read_and_observe};

/// Default guest directory of the data file.
pub const DATA_FILE_DIR: &[u8] = b"/run/rvisor";
/// Guest path of the data file under the default directory.
pub const DATA_FILE_PATH: &[u8] = b"/run/rvisor/data";
/// [`FileOps`] slot of the data file.
pub const DATA_FILE_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 24);
/// Open descriptions per [`DataFile`] that may hold a host connection.
pub const MAX_CONNS: usize = 64;
/// Receive buffer per connection.
pub const RX_BUF: usize = 64 << 10;

/// Node name of the data file inside [`DATA_FILE_DIR`] (`/run/rvisor`).
pub const DATA_FILE_NAME: &[u8] = b"data";
/// Device number of the data file character node (major 240: Linux local/experimental char).
pub const DATA_FILE_RDEV: u64 = makedev(240, 0);
/// Linux `ECONNRESET` (104), returned on the first `read` after clone detachment.
const ECONNRESET: Errno = Errno(104);
/// Never a connection id: ids start at 1, and `O_PATH` descriptions carry 0.
const STOP: Token = Token(0);
const INTEREST: Interest = Interest::READABLE.add(Interest::WRITABLE);
const FAILED: PollEvents =
    PollEvents(PollEvents::IN.0 | PollEvents::OUT.0 | PollEvents::ERR.0 | PollEvents::HUP.0);
const DETACHED: PollEvents = PollEvents(
    PollEvents::IN.0
        | PollEvents::OUT.0
        | PollEvents::ERR.0
        | PollEvents::HUP.0
        | PollEvents::RDHUP.0,
);

struct State {
    /// Host Unix-socket connection; `None` once detached for snapshot/clone.
    stream: Option<UnixStream>,
    /// `OUT`, `RDHUP`, `HUP`, `ERR` as last reported; `IN` only once the file has failed.
    ready: PollEvents,
    rx: Box<[u8]>,
    start: usize,
    end: usize,
    /// The last fill stopped at `WouldBlock`, so anything newer raises an edge.
    drained: bool,
    eof: bool,
    rx_err: Option<Errno>,
    filter: Option<ConnFilter>,
}

impl State {
    fn readable(&self) -> bool {
        self.start < self.end
            || self.eof
            || self.rx_err.is_some()
            || self
                .filter
                .as_ref()
                .is_some_and(ConnFilter::has_injectable_local_replies)
    }

    fn events(&self) -> PollEvents {
        if self.readable() {
            self.ready | PollEvents::IN
        } else {
            self.ready
        }
    }

    /// Move what the socket holds (and any frame-boundary-aligned local error replies) into
    /// the receive buffer, until it would block or the buffer is full.
    fn fill(&mut self) {
        if self.stream.is_none() {
            return;
        }
        if self.start == self.end {
            (self.start, self.end) = (0, 0);
        } else if self.end == self.rx.len() {
            self.rx.copy_within(self.start..self.end, 0);
            (self.start, self.end) = (0, self.end - self.start);
        }
        self.drained = false;

        // Drain any locally-synthesized error frames first when at a clean upstream boundary.
        // If `rx` fills before all local replies are copied out, stop before reading upstream
        // so a local error frame is never split by upstream bytes.
        if let Some(ref mut filter) = self.filter
            && filter.has_injectable_local_replies()
        {
            let n = filter.drain_local_replies_into(&mut self.rx[self.end..]);
            self.end += n;
            if filter.has_local_replies() {
                return;
            }
        }

        while self.end < self.rx.len() && !self.eof && self.rx_err.is_none() {
            let Some(stream) = self.stream.as_mut() else {
                break;
            };
            match read_and_observe(stream, &mut self.rx[self.end..], self.filter.as_mut()) {
                Ok(0) => self.eof = true,
                Ok(n) => {
                    self.end += n;
                    if let Some(ref mut filter) = self.filter
                        && filter.has_injectable_local_replies()
                    {
                        let added = filter.drain_local_replies_into(&mut self.rx[self.end..]);
                        self.end += added;
                        if filter.has_local_replies() {
                            return;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.drained = true;
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.rx_err = Some(errno(&e)),
            }
        }

        if let Some(ref mut filter) = self.filter
            && self.end < self.rx.len()
            && filter.has_injectable_local_replies()
        {
            let n = filter.drain_local_replies_into(&mut self.rx[self.end..]);
            self.end += n;
            if filter.has_local_replies() {
                self.drained = false;
            }
        }
    }
}

struct Conn {
    queue: Handle<WaitQueue>,
    state: Mutex<State>,
}

impl Conn {
    /// Every host call on the socket runs under this lock.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(
        &self,
        buf: &mut [u8],
        shared: &Shared,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut notify_out = false;
        let res = {
            let mut st = self.state();
            if st.start == st.end {
                st.fill();
            }
            if st.start < st.end {
                let n = buf.len().min(st.end - st.start);
                buf[..n].copy_from_slice(&st.rx[st.start..st.start + n]);
                st.start += n;
                if (!st.drained
                    || st
                        .filter
                        .as_ref()
                        .is_some_and(ConnFilter::has_injectable_local_replies))
                    && st.start == st.end
                {
                    st.fill();
                }
                if st
                    .filter
                    .as_mut()
                    .is_some_and(ConnFilter::take_cleared_local_backpressure)
                {
                    st.ready |= PollEvents::OUT;
                    notify_out = true;
                }
                Ok(n)
            } else if let Some(e) = st.rx_err.take() {
                st.eof = true;
                Err(e)
            } else if st.eof {
                Ok(0)
            } else {
                Err(Errno::EAGAIN)
            }
        };
        if notify_out {
            shared.notify(self, PollEvents::OUT, thread);
        }
        res
    }

    fn write(
        &self,
        data: &[u8],
        shared: &Shared,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        let mut notify_in = false;
        let res = {
            let mut st = self.state();
            if st.stream.is_none() {
                return Err(Errno::EPIPE);
            }
            if st.filter.is_some() {
                let State {
                    stream,
                    ready,
                    filter,
                    ..
                } = &mut *st;
                let stream = stream.as_mut().expect("checked");
                let f = filter.as_mut().expect("checked");
                match f.write(stream, data) {
                    Ok((n, produced_reply)) => {
                        if f.has_tx_pending() || n < data.len() {
                            ready.0 &= !PollEvents::OUT.0;
                        }
                        if produced_reply {
                            st.fill();
                            notify_in = st.readable();
                        }
                        Ok(n)
                    }
                    Err(e) => {
                        if e == Errno::EAGAIN {
                            ready.0 &= !PollEvents::OUT.0;
                        }
                        Err(e)
                    }
                }
            } else {
                let stream = st.stream.as_mut().expect("checked");
                match stream.write(data) {
                    Ok(n) => {
                        if n < data.len() {
                            st.ready.0 &= !PollEvents::OUT.0;
                        }
                        Ok(n)
                    }
                    Err(e) => {
                        if e.kind() == io::ErrorKind::WouldBlock {
                            st.ready.0 &= !PollEvents::OUT.0;
                        }
                        Err(errno(&e))
                    }
                }
            }
        };
        if notify_in {
            shared.notify(self, PollEvents::IN, thread);
        }
        res
    }

    fn readiness(&self) -> PollEvents {
        let mut st = self.state();
        if !st.readable() {
            st.fill();
        }
        st.events()
    }
}

fn errno(e: &io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno)
}

struct Shared {
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
    conns: RwLock<HashMap<u64, Arc<Conn>>>,
    /// Number of entries in `conns` currently holding a live host `UnixStream`.
    active_conns: AtomicUsize,
    next_id: AtomicU64,
    stop: AtomicBool,
    failed: AtomicBool,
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
            let had_stream = {
                let mut st = conn.state();
                st.stream.take().is_some()
            };
            if had_stream {
                self.active_conns.fetch_sub(1, Ordering::AcqRel);
            }
            self.tasks.wait_table().destroy_queue(conn.queue, thread);
        }
    }

    fn notify(&self, conn: &Conn, ev: PollEvents, thread: &RegisteredThread) {
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .wait_table()
            .notify(conn.queue, ev.bits(), thread, &mut deferred);
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
    }

    fn fail(&self, thread: &RegisteredThread) {
        self.failed.store(true, Ordering::Release);
        let conns: Vec<_> = self
            .conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for conn in conns {
            conn.state().ready |= FAILED;
            self.notify(&conn, FAILED, thread);
        }
    }
}

fn guest_events(event: &mio::event::Event) -> PollEvents {
    let mut ev = PollEvents::EMPTY;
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
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        match polled {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("data-file-wake: poll failed, data file now fails: {e}");
                shared.fail(&thread);
                return;
            }
            Ok(()) => {}
        }
        for event in &events {
            let Some(conn) = shared.conn(event.token().0 as u64) else {
                continue;
            };
            let mut ev = guest_events(event);
            let detached = {
                let mut st = conn.state();
                if st.stream.is_none() {
                    true
                } else {
                    if ev.contains(PollEvents::OUT) && st.filter.is_some() {
                        let State { stream, filter, .. } = &mut *st;
                        if let (Some(stream), Some(f)) = (stream.as_mut(), filter.as_mut())
                            && matches!(f.flush_tx(stream), Ok(false))
                        {
                            ev.0 &= !PollEvents::OUT.0;
                        }
                    }
                    st.ready |= ev;
                    if event.is_readable() || event.is_read_closed() || event.is_error() {
                        st.fill();
                        if st.readable() {
                            ev |= PollEvents::IN;
                        }
                        if st
                            .filter
                            .as_mut()
                            .is_some_and(ConnFilter::take_cleared_local_backpressure)
                        {
                            st.ready |= PollEvents::OUT;
                            ev |= PollEvents::OUT;
                        }
                    }
                    false
                }
            };
            if !detached && ev != PollEvents::EMPTY {
                shared.notify(&conn, ev, &thread);
            }
        }
    }
}

/// [`FileOps`] of the guest data file; one host connection per open file description.
pub struct DataFile {
    socket: PathBuf,
    scope: Option<Arc<ScopeState>>,
    domain: Arc<QuiescenceDomain>,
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
    ) -> Result<Arc<Self>, Errno> {
        Self::install_inner(vfs, thread, fs_ctx, dir, socket.into(), None)
    }

    /// Create a scoped data file enforcing `scope` (namespace pinning, guest opcode allowlist,
    /// and per-sandbox `object_id` / `session_id` isolation).
    pub fn install_scoped(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        socket: impl Into<PathBuf>,
        scope: DataScope,
    ) -> Result<Arc<Self>, Errno> {
        Self::install_inner(vfs, thread, fs_ctx, dir, socket.into(), Some(scope))
    }

    fn install_inner(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        socket: PathBuf,
        scope: Option<DataScope>,
    ) -> Result<Arc<Self>, Errno> {
        let file = match scope {
            Some(s) => Self::new_scoped(vfs, socket, s),
            None => Self::new(vfs, socket),
        }
        .map_err(|e| errno(&e))?;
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
        let spec = CreateInodeSpec::char_dev(0o666, DATA_FILE_RDEV, DATA_FILE_KIND, 0);
        let created = vfs
            .mounts()
            .get_fs_for_thread(thread, at.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.create_entry(thread, at.dentry, DATA_FILE_NAME, &spec, false));
        vfs.unpin_path(thread, at);
        created?;
        Ok(file)
    }

    /// Construct an unscoped [`DataFile`] backed by the host Unix socket at `socket`, without
    /// creating a directory entry. Intended for callers (such as `rvisor-warden`) that attach the
    /// node into an already-mounted [`rvisor_warden_guestfs::GuestFs`] tree.
    pub fn new(vfs: &Vfs, socket: impl Into<PathBuf>) -> io::Result<Arc<Self>> {
        Self::build(vfs, socket.into(), None)
    }

    /// Construct a scoped [`DataFile`] enforcing `scope` without creating a directory entry.
    pub fn new_scoped(
        vfs: &Vfs,
        socket: impl Into<PathBuf>,
        scope: DataScope,
    ) -> io::Result<Arc<Self>> {
        Self::build(vfs, socket.into(), Some(ScopeState::new(scope)))
    }

    fn build(vfs: &Vfs, socket: PathBuf, scope: Option<Arc<ScopeState>>) -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = Waker::new(&registry, STOP)?;
        let shared = Arc::new(Shared {
            tasks: Arc::clone(vfs.tasks()),
            epoll: Arc::clone(vfs.epoll_registry()),
            conns: RwLock::new(HashMap::new()),
            active_conns: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let bg = Arc::clone(&shared);
        let domain = Arc::clone(vfs.quiescence());
        let bg_domain = Arc::clone(&domain);
        let wake_thread = thread::Builder::new()
            .name("data-file-wake".into())
            .spawn(move || wake_loop(poll, &bg, &bg_domain))?;
        Ok(Arc::new(Self {
            socket,
            scope,
            domain,
            shared,
            registry,
            waker,
            wake_thread: Some(wake_thread),
        }))
    }

    /// Number of open file descriptions currently holding a live host connection.
    pub fn open_count(&self) -> usize {
        self.shared.active_conns.load(Ordering::Acquire)
    }

    /// Number of open file description entries tracked in the connection table (including
    /// detached descriptions not yet closed by the guest). Drops to `0` once all fds close.
    pub fn tracked_fd_count(&self) -> usize {
        self.shared
            .conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Upstream host Unix socket path backing this data file.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Current `(allowed_objects, allowed_sessions)` grant counts when scoped, or `(0, 0)` when
    /// unscoped.
    pub fn scope_grant_counts(&self) -> (usize, usize) {
        self.scope.as_ref().map_or((0, 0), |s| s.grant_counts())
    }

    /// Attached [`LeaseGuardian`] when scoped with a guardian, or `None` otherwise.
    pub fn guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        self.scope.as_ref().and_then(|s| s.guardian())
    }

    /// Detach every open `/run/rvisor/data` host connection and wipe all scoped object/session
    /// grants and per-connection buffers for snapshot/clone hygiene.
    ///
    /// - Immediately deregisters and closes every live host Unix-socket connection so a cloned
    ///   sandbox can never inherit or reuse its parent's host connection or `session_id`.
    /// - Clears buffered RX/TX frames, pending capture state, and scoped `allowed_objects` /
    ///   `allowed_sessions` grants (preserving namespace pinning).
    /// - Marks each pre-clone open description as detached (`POLLHUP | POLLERR | POLLIN | POLLOUT
    ///   | POLLRDHUP`), returning `EPIPE` on `write` and `ECONNRESET` then EOF (`0`) on `read`,
    ///   and wakes any blocked readers/writers/pollers immediately.
    /// - Subsequent `open("/run/rvisor/data")` calls establish brand-new host connections cleanly.
    ///
    /// Returns the number of live host connections detached.
    pub fn detach_for_clone(&self) -> usize {
        let thread = self.domain.register();
        self.detach_for_clone_with_thread(&thread)
    }

    /// Same as [`Self::detach_for_clone`], reusing the caller's [`RegisteredThread`].
    pub fn detach_for_clone_with_thread(&self, thread: &RegisteredThread) -> usize {
        let mut detached = 0usize;
        let to_notify: Vec<Arc<Conn>> = {
            // Hold the `conns` write lock across the per-connection detach loop and
            // `scope.clear_grants()` so no concurrent `on_open()` can insert a fresh host
            // connection mid-detach and the wake thread cannot observe a late parent reply and
            // re-grant an object_id or session_id before grants are cleared.
            // Preserves the `conns` -> `conn.state` -> `scope` lock order; wait-queue
            // notifications run after dropping `conns`.
            let conns_guard = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
            let conns: Vec<Arc<Conn>> = conns_guard.values().cloned().collect();

            for conn in &conns {
                let mut st = conn.state();
                let had = if let Some(mut stream) = st.stream.take() {
                    let _ = self.registry.deregister(&mut stream);
                    drop(stream);
                    self.shared.active_conns.fetch_sub(1, Ordering::AcqRel);
                    detached += 1;
                    true
                } else {
                    false
                };
                // Wipe all buffered bytes and per-connection filter state (`tx_out`,
                // `local_replies`, `pending_creates`, `pending_sessions`, parser state).
                st.rx = Box::new([]);
                st.start = 0;
                st.end = 0;
                st.drained = true;
                st.eof = true;
                if had {
                    st.rx_err = Some(ECONNRESET);
                }
                st.filter = None;
                st.ready |= DETACHED;
            }

            if let Some(ref scope) = self.scope {
                scope.clear_grants();
            }

            conns
        };

        for conn in to_notify {
            self.shared.notify(&conn, DETACHED, thread);
        }

        detached
    }

    /// Create a fresh [`DataFile`] for a cloned sandbox backed by the same upstream socket path,
    /// with zero inherited host connections, buffers, session/object grants, or [`LeaseGuardian`].
    ///
    /// If `new_scope` is `Some(scope)`, installs that fresh [`DataScope`]; if `None` and `self`
    /// was scoped, preserves only the pinned `namespace` with empty `allowed_objects`, empty
    /// `allowed_sessions`, and `guardian: None` so a clone never drops namespace pinning, inherits
    /// parent grants, or aliases the parent's [`LeaseGuardian`].
    pub fn clone_for_new_sandbox(
        &self,
        vfs: &Vfs,
        new_scope: Option<DataScope>,
    ) -> io::Result<Arc<Self>> {
        let scope = match new_scope {
            Some(s) => Some(ScopeState::new(s)),
            None => self
                .scope
                .as_ref()
                .map(|existing| ScopeState::new(DataScope::new(existing.namespace()))),
        };
        Self::build(vfs, self.socket.clone(), scope)
    }

    fn conn(&self, ctx: &FileOpContext<'_>) -> Result<Arc<Conn>, Errno> {
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(Errno::EIO);
        }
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
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        self.conn(ctx)?.read(buf, &self.shared, ctx.thread)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        self.conn(ctx)?.write(data, &self.shared, ctx.thread)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        self.conn(ctx).map_or(FAILED, |c| c.readiness())
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        self.shared
            .conn(ctx.backend_aux)
            .map_or_else(Vec::new, |c| vec![c.queue])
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
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(Errno::EIO);
        }
        // Held across the connect so the cap cannot be overshot, and so the wake thread, which
        // looks a token up under the read lock, cannot drop the first event of a new connection.
        let mut conns = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
        if self.shared.active_conns.load(Ordering::Acquire) >= MAX_CONNS {
            return Err(Errno::ENFILE);
        }
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| errno(&e))?;
        let waits = self.shared.tasks.wait_table();
        let queue = waits.create_queue(thread).map_err(|_| Errno::ENOMEM)?;
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self
            .registry
            .register(&mut stream, Token(id as usize), INTEREST)
        {
            drop(conns);
            waits.destroy_queue(queue, thread);
            return Err(errno(&e));
        }
        let conn = Conn {
            queue,
            state: Mutex::new(State {
                stream: Some(stream),
                ready: PollEvents::OUT,
                rx: vec![0u8; RX_BUF].into_boxed_slice(),
                start: 0,
                end: 0,
                drained: false,
                eof: false,
                rx_err: None,
                filter: self.scope.as_ref().map(|s| ConnFilter::new(Arc::clone(s))),
            }),
        };
        conns.insert(id, Arc::new(conn));
        self.shared.active_conns.fetch_add(1, Ordering::AcqRel);
        Ok((inode_backend_id, id))
    }

    fn abort_open(&self, thread: &RegisteredThread, _backend_id: u64, backend_aux: u64) {
        self.shared.remove(backend_aux, thread);
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.shared.remove(ctx.backend_aux, ctx.thread);
    }
}
