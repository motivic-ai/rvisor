//! Guest-visible `/run/rvisor/data` character-device file bridged over `rvisor_ring::RingPair`
//! shared memory to a local `WorkerDataDaemon`.
//!
//! [`WorkerRelayDataFile`] implements [`rvisor_kernel_fs::FileOps`] at the same guest path
//! (`/run/rvisor/data`, [`DATA_FILE_KIND`], [`DATA_FILE_RDEV`]) as [`super::DataFile`] and speaks
//! standard **`RVDT` v2** on guest `write(2)` / `read(2)`. Each open file description connects a
//! [`WardenDataClient`] session over `SCM_RIGHTS` + `rvisor_ring::RingPair`, executing same-worker
//! `Ring` and `Queue` RPCs directly over shared memory with zero TCP/network hops and zero wake
//! thread hops.
//!
//! ## Worker-Local `RVDT` v2 Behavioral Differences
//!
//! Opcodes and objects routed upstream (e.g. `Dict`, `Counter`, `Lock`, `Future`, durable/regional
//! objects) are forwarded as raw `RVDT` v2 frames to `rvisor-infra-data` with full upstream
//! semantics (`wait_ms`, `FLAG_CANCEL`, `max_wait_ms`, Raft durability). Compared to upstream
//! `rvisor-infra-data`, the worker-local shared-memory fast path (`Ring` and `Queue` objects hosted
//! in `WorkerDataDaemon`) has the following intentional local-SHM boundary differences:
//!
//! - **`wait_ms` is ignored**: local `RingFetch` and `QueueGet` execute synchronously against
//!   shared memory and never long-poll; `wait_ms` is parsed for wire compatibility and ignored.
//! - **`FLAG_CANCEL` is ignored**: `FLAG_CANCEL` is accepted in the `RVDT` v2 flag mask for wire
//!   compatibility, but because local shared-memory RPCs complete immediately without in-flight
//!   server waits, it has no effect.
//! - **`RingFetch` local-vs-upstream behavior**: reader cursors for local rings are tracked in
//!   `WorkerDataDaemon` rather than upstream `rvisor-infra-data`, and an explicit `from_seq`
//!   (`from_seq != u64::MAX`) past `tail_seq` returns `STATUS_INVALID_ARGUMENT` rather than
//!   returning an empty batch or waiting.
//! - **`QueuePut` `max_wait_ms`**: non-zero `max_wait_ms` returns `STATUS_INVALID_ARGUMENT` on the
//!   worker-local shared-memory fast path (supported on upstream `rvisor-infra-data`).
//! - **Per-sandbox `created` bit**: `CreateOrOpenObject`'s `created` response bit indicates
//!   whether *this sandbox* had not yet opened the object (per-sandbox grant tracking), rather
//!   than whether `WorkerDataDaemon` newly created the object across all sandboxes.
//!
//! ## What an error status means for a write
//!
//! The rule of `rvisor-infra-data`'s `WIRE_PROTOCOL.md` section 3 holds on this path: `Timeout`
//! is the only status after which a request that changes state may have been applied. Neither hop
//! automatically resends a mutation whose outcome is unknown. The guest gets `Timeout` when
//!
//! - the data service answered `Timeout` itself (the reply is passed on unchanged);
//! - the daemon wrote the request to the data service and no usable answer came back (`RVDR`
//!   status 11, `OutcomeUnknown`);
//! - the request was put on the ring to the daemon and the ring failed, timed out, or returned
//!   something that is not the answer, before an answer was read. This covers worker-local
//!   `Ring` and `Queue` calls too.
//!
//! A request that was never handed over is `InternalError`: no daemon to connect to, a ring the
//! daemon had already closed, or a daemon that could not reach any data service (`RVDR`
//! status 8, `UpstreamUnavailable`). One case of it is still reported as `Timeout`: a ring that
//! stayed full until the wait ran out. After a transport failure the session is torn down and
//! the next request on the same file description reconnects.

mod conn;
mod dispatch;
mod handlers_queue;
mod handlers_ring;
mod registry;
#[cfg(test)]
mod tests;
mod wire;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, WaitQueue};
use rvisor_kernel_fs::{
    CreateInodeSpec, FileOpContext, FileOps, LookupFlags, OpenFlags, PollEvents, Stat, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_protocol::JobId;
use rvisor_protocol::wire::rvdt::{
    DATA_OBJECT_ID_LOCAL_BIT as LOCAL_OBJECT_ID_BIT, FRAME_HEADER_LEN,
};

use super::client::WardenDataClient;
use super::error::WardenDataError;
use super::guardian::LeaseGuardian;
use super::guest_file::{DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_RDEV, MAX_CONNS};
use super::proto::RVDR_HEADER_LEN;
use super::scope::{DataScope, ScopeState};

use conn::{RelayConn, RelayConnState, TxPhase};
use registry::{ObjectRegistry, RelayShared};

/// Maximum queued unread reply bytes per connection before `write(2)` returns `EAGAIN`.
pub(super) const MAX_RX_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum tracked `(object_id -> spec)` or `(reader_name -> u64)` entries per sandbox file.
pub(super) const MAX_TRACKED_ENTRIES: usize = 65_536;
/// Bounded retry window when reconnecting to a restarting `WorkerDataDaemon`.
pub(super) const RECONNECT_RETRY_BUDGET: Duration = Duration::from_millis(250);
/// Sleep step between transient reconnect attempts during a daemon restart window.
pub(super) const RECONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(5);
/// Per-attempt connect/handshake timeout during reconnect so a hung socket never wedges guest I/O.
pub(super) const RECONNECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default per-RPC timeout restored after a successful reconnect.
pub(super) const STEADY_RPC_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) const LOCAL_OBJECT_ID_BASE: u64 = LOCAL_OBJECT_ID_BIT + 1;
/// `RVDR` `UpstreamRelay` wire overhead (`RVDR_HEADER_LEN` + `object_id: u64` + `len: u32`).
pub(super) const RVDR_UPSTREAM_OVERHEAD: usize = RVDR_HEADER_LEN + 8 + 4;
/// `RVDR` `UpstreamReply` wire overhead (`RVDR_HEADER_LEN` + `reply_len: u32` + `RVDT` header).
pub(super) const RVDR_UPSTREAM_REPLY_OVERHEAD: usize = RVDR_HEADER_LEN + 4 + FRAME_HEADER_LEN;

// `RVDT` v2 `ObjectKind` discriminants.
pub(super) const OBJECT_KIND_RING: u8 = 1;
pub(super) const OBJECT_KIND_QUEUE: u8 = 2;

/// Linux `ECONNRESET` (104), returned on the first `read` after clone detachment.
pub(super) const ECONNRESET: Errno = Errno(104);
/// Linux `ETIMEDOUT` (110).
pub(super) const ETIMEDOUT: Errno = Errno(110);

pub(super) const DETACHED: PollEvents = PollEvents(
    PollEvents::IN.0
        | PollEvents::OUT.0
        | PollEvents::ERR.0
        | PollEvents::HUP.0
        | PollEvents::RDHUP.0,
);
pub(super) const FAILED: PollEvents =
    PollEvents(PollEvents::IN.0 | PollEvents::OUT.0 | PollEvents::ERR.0 | PollEvents::HUP.0);

/// Guest-visible `/run/rvisor/data` [`FileOps`] backed by `rvisor_ring::RingPair` shared memory
/// to a local `WorkerDataDaemon`.
pub struct WorkerRelayDataFile {
    relay_sock: PathBuf,
    domain: Arc<QuiescenceDomain>,
    shared: Arc<RelayShared>,
}

impl WorkerRelayDataFile {
    /// Create and install `/run/rvisor/data` (or `<dir>/data`) in `vfs`, backed by the
    /// `WorkerDataDaemon` Unix handshake socket at `relay_sock`.
    pub fn install(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        namespace: Option<String>,
    ) -> Result<Arc<Self>, Errno> {
        let file = Self::new(vfs, relay_sock, job_id, namespace);
        Self::register_in_vfs(vfs, thread, fs_ctx, dir, file)
    }

    /// Create and install a scoped `/run/rvisor/data` (or `<dir>/data`) in `vfs` with an explicit
    /// [`DataScope`] (including optional pre-authorized objects and [`LeaseGuardian`]).
    pub fn install_scoped(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        scope: DataScope,
    ) -> Result<Arc<Self>, Errno> {
        let file = Self::new_scoped(vfs, relay_sock, job_id, scope);
        Self::register_in_vfs(vfs, thread, fs_ctx, dir, file)
    }

    fn register_in_vfs(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        file: Arc<Self>,
    ) -> Result<Arc<Self>, Errno> {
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

    /// Construct a [`WorkerRelayDataFile`] without creating a VFS directory entry.
    pub fn new(
        vfs: &Vfs,
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        namespace: Option<String>,
    ) -> Arc<Self> {
        let scope = namespace.map(|ns| ScopeState::new(DataScope::new(ns)));
        Self::build(vfs, relay_sock.into(), job_id, scope)
    }

    /// Construct a scoped [`WorkerRelayDataFile`] with an explicit [`DataScope`] (including
    /// optional [`LeaseGuardian`] and pre-authorized upstream object IDs).
    pub fn new_scoped(
        vfs: &Vfs,
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        scope: DataScope,
    ) -> Arc<Self> {
        Self::build(vfs, relay_sock.into(), job_id, Some(ScopeState::new(scope)))
    }

    fn build(
        vfs: &Vfs,
        relay_sock: PathBuf,
        job_id: JobId,
        scope: Option<Arc<ScopeState>>,
    ) -> Arc<Self> {
        let shared = Arc::new(RelayShared {
            tasks: Arc::clone(vfs.tasks()),
            epoll: Arc::clone(vfs.epoll_registry()),
            relay_sock: relay_sock.clone(),
            job_id,
            scope,
            conns: RwLock::new(HashMap::new()),
            active_conns: AtomicUsize::new(0),
            reserved_conns: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            objects: RwLock::new(ObjectRegistry::new()),
            actor_ids: RwLock::new(HashMap::new()),
            next_actor_id: AtomicU64::new(1),
        });
        Arc::new(Self {
            relay_sock,
            domain: Arc::clone(vfs.quiescence()),
            shared,
        })
    }

    /// Number of open file descriptions currently holding a live `WardenDataClient` session.
    pub fn open_count(&self) -> usize {
        self.shared.active_conns.load(Ordering::Acquire)
    }

    /// Number of open file description entries tracked in the connection table (including
    /// detached descriptions not yet closed by the guest).
    pub fn tracked_fd_count(&self) -> usize {
        self.shared
            .conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Path to the local `WorkerDataDaemon` Unix handshake socket.
    pub fn relay_socket_path(&self) -> &Path {
        &self.relay_sock
    }

    /// Job identifier passed to `WorkerDataDaemon` during `RVDR` `Hello`.
    pub fn job_id(&self) -> JobId {
        self.shared.job_id
    }

    /// Pinned namespace, if configured.
    pub fn namespace(&self) -> Option<&str> {
        self.shared.namespace()
    }

    /// Attached [`LeaseGuardian`] when scoped with a guardian, or `None` otherwise.
    pub fn guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        self.shared.scope.as_ref().and_then(|s| s.guardian())
    }

    /// Current `(allowed_objects, allowed_sessions)` upstream scope grant counts, or `(0, 0)` if
    /// unscoped.
    pub fn scope_grant_counts(&self) -> (usize, usize) {
        self.shared
            .scope
            .as_ref()
            .map_or((0, 0), |s| s.grant_counts())
    }

    /// Detach every open `/run/rvisor/data` shared-memory session and wipe all tracked object
    /// grants and per-connection buffers for snapshot/clone hygiene.
    ///
    /// Returns the number of live `WardenDataClient` sessions detached.
    pub fn detach_for_clone(&self) -> usize {
        let thread = self.domain.register();
        self.detach_for_clone_with_thread(&thread)
    }

    /// Alias for [`Self::detach_for_clone`], matching `DataFile::detach_for_clone` semantics so a
    /// cloned sandbox can cleanly drop all inherited `WardenDataClient` / `RingPair` connections
    /// without sharing a parent's `RingPair`.
    pub fn detach_all_connections(&self) -> usize {
        self.detach_for_clone()
    }

    /// Same as [`Self::detach_all_connections`], reusing the caller's [`RegisteredThread`].
    pub fn detach_all_connections_with_thread(&self, thread: &RegisteredThread) -> usize {
        self.detach_for_clone_with_thread(thread)
    }

    /// Same as [`Self::detach_for_clone`], reusing the caller's [`RegisteredThread`].
    pub fn detach_for_clone_with_thread(&self, thread: &RegisteredThread) -> usize {
        let mut detached = 0usize;
        let to_notify: Vec<Arc<RelayConn>> = {
            let conns_guard = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
            let conns: Vec<Arc<RelayConn>> = conns_guard.values().cloned().collect();

            for conn in &conns {
                let mut st = conn.state();
                let had = if let Some(mut client) = st.client.take() {
                    client.close();
                    self.shared.active_conns.fetch_sub(1, Ordering::AcqRel);
                    detached += 1;
                    true
                } else {
                    false
                };
                if std::mem::replace(&mut st.slot_reserved, false) {
                    self.shared.reserved_conns.fetch_sub(1, Ordering::AcqRel);
                }
                let was_active = had || st.needs_reconnect;
                st.needs_reconnect = false;
                st.client_object_ids.clear();
                st.tx = TxPhase::Poisoned;
                st.rx.clear();
                st.rx.shrink_to_fit();
                st.rx_start = 0;
                st.write_backpressure = false;
                st.eof = true;
                st.detached = true;
                if was_active {
                    st.rx_err = Some(ECONNRESET);
                }
            }

            self.shared.clear_grants();
            conns
        };

        for conn in to_notify {
            self.shared.notify(&conn, DETACHED, thread);
        }

        detached
    }

    /// Create a fresh [`WorkerRelayDataFile`] for a cloned sandbox backed by the same local
    /// `WorkerDataDaemon` socket path, with zero inherited shared-memory sessions, buffers, or
    /// object grants.
    ///
    /// If `new_namespace` is `Some(ns)`, pins the clone to `ns`; if `None`, preserves the
    /// parent's namespace pinning (if any).
    pub fn clone_for_new_sandbox(
        &self,
        vfs: &Vfs,
        new_job_id: JobId,
        new_namespace: Option<String>,
    ) -> Arc<Self> {
        self.clone_for_new_sandbox_with_scope(vfs, new_job_id, new_namespace.map(DataScope::new))
    }

    /// Create a fresh [`WorkerRelayDataFile`] for a cloned sandbox backed by the same local
    /// `WorkerDataDaemon` socket path, with zero inherited shared-memory sessions, buffers,
    /// session/object grants, or [`LeaseGuardian`].
    ///
    /// Matches [`super::DataFile::clone_for_new_sandbox`] semantics: if `new_scope` is
    /// `Some(scope)`, installs that fresh [`DataScope`]; if `None` and `self` was scoped,
    /// preserves only the pinned `namespace` with empty `allowed_objects`, empty
    /// `allowed_sessions`, and `guardian: None` so a clone never drops namespace pinning,
    /// inherits parent grants, or aliases the parent's [`LeaseGuardian`].
    pub fn clone_for_new_sandbox_with_scope(
        &self,
        vfs: &Vfs,
        new_job_id: JobId,
        new_scope: Option<DataScope>,
    ) -> Arc<Self> {
        let scope = match new_scope {
            Some(s) => Some(ScopeState::new(s)),
            None => self
                .shared
                .scope
                .as_ref()
                .map(|existing| ScopeState::new(DataScope::new(existing.namespace()))),
        };
        Self::build(vfs, self.relay_sock.clone(), new_job_id, scope)
    }

    fn conn(&self, ctx: &FileOpContext<'_>) -> Result<Arc<RelayConn>, Errno> {
        self.shared.conn(ctx.backend_aux).ok_or(Errno::EBADF)
    }
}

impl FileOps for WorkerRelayDataFile {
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
        let mut conns = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
        if self.shared.reserved_conns.load(Ordering::Acquire) >= MAX_CONNS {
            return Err(Errno::ENFILE);
        }
        let client = WardenDataClient::connect_unix(&self.relay_sock, self.shared.job_id)
            .map_err(warden_err_to_errno)?;
        let waits = self.shared.tasks.wait_table();
        let queue = waits.create_queue(thread).map_err(|_| Errno::ENOMEM)?;
        let id = self.shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let conn = Arc::new(RelayConn {
            queue,
            state: Mutex::new(RelayConnState::new(client)),
        });
        conns.insert(id, conn);
        self.shared.reserved_conns.fetch_add(1, Ordering::AcqRel);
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

fn warden_err_to_errno(err: WardenDataError) -> Errno {
    match err {
        WardenDataError::Io(e) => e.raw_os_error().map_or(Errno::EIO, Errno),
        WardenDataError::TimedOut => ETIMEDOUT,
        WardenDataError::Closed => ECONNRESET,
        _ => Errno::EIO,
    }
}
