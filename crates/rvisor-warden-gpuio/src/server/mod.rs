//! Multi-threaded GPU device broker server (`BrokerServer`).
//!
//! Holds host device descriptors, a size-sealed fixed-address `memfd` shared parameter arena,
//! per-epoch decoupled-slot lock-free SHM ioctl rings serviced by a bounded worker thread pool,
//! generation-tokened edge-triggered `epoll` poll latches, and two-phase
//! `Standby`/`CommitActive`/`Detach` upgrade state with automatic last-detach teardown.
//! `CommitActive` fences the old epoch and waits for running ioctls before granting the
//! new ring. On timeout the standby can retry or detach while the broker has no active.
//!
//! Contains zero driver ABI knowledge.
//!
//! Lock hierarchy (strictly acyclic to prevent deadlocks):
//! `control_gate` -> `roles` -> `workers.state` -> leaf locks (`fds`, `mappings`, `poll`).

mod shared;
#[cfg(test)]
mod tests;

use std::fs::{self, Permissions};
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub use crate::cli::BrokerConfig;
use crate::error::{BrokerError, Result};
use crate::protocol::{AttachReply, AttachRole, Request, Response, WardenRole};
use crate::ring::{IoctlJobRequest, IoctlRing};
use crate::sys;
use crate::uds::UdsFrameReader;

use shared::{BrokerShared, ConnId, ReplyWriter, UdsIoctlJob};

/// Pluggable host `ioctl` execution backend.
///
/// Production builds use [`RealIoctlExecutor`], which invokes `libc::ioctl` directly.
/// Tests may supply a custom executor to verify deterministic worker-pool saturation
/// and concurrency invariants without requiring physical GPU hardware.
pub trait IoctlExecutor: Send + Sync + 'static {
    /// Executes an ioctl against `raw_fd` with raw request code `request` and `arg`.
    ///
    /// # Safety
    /// `raw_fd` is guaranteed open for the duration of the call. If `arena_len > 0`,
    /// `arg` points to at least `arena_len` valid bytes inside the live shared arena.
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        arena_len: u32,
    ) -> Result<i32>;
}

/// Default production ioctl executor invoking Linux `libc::ioctl(2)`.
#[derive(Copy, Clone, Debug, Default)]
pub struct RealIoctlExecutor;

impl IoctlExecutor for RealIoctlExecutor {
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> Result<i32> {
        // SAFETY: Propagated from trait contract.
        unsafe { sys::raw_ioctl(raw_fd, request, arg) }
    }
}

/// Safe [`IoctlExecutor`] over a function of `(raw_fd, request, block)` for stand-in
/// drivers: the parameter block is copied into a private buffer and back, so the function
/// never sees the shared arena. `Err(errno)` fails the ioctl with that errno.
pub struct FnExecutor<F>(pub F);

impl<F> IoctlExecutor for FnExecutor<F>
where
    F: Fn(RawFd, u64, &mut [u8]) -> std::result::Result<i32, i32> + Send + Sync + 'static,
{
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        arena_len: u32,
    ) -> Result<i32> {
        let errno = |errno| BrokerError::from_errno(errno, "ioctl");
        if arena_len == 0 {
            return (self.0)(raw_fd, request, &mut []).map_err(errno);
        }
        let mut block = vec![0u8; arena_len as usize];
        // SAFETY: the trait contract gives `arena_len` valid bytes at `arg` when non-zero.
        unsafe { ptr::copy_nonoverlapping(arg.cast::<u8>(), block.as_mut_ptr(), block.len()) };
        let ret = (self.0)(raw_fd, request, &mut block).map_err(errno)?;
        // SAFETY: as above.
        unsafe { ptr::copy_nonoverlapping(block.as_ptr(), arg.cast::<u8>(), block.len()) };
        Ok(ret)
    }
}

/// Handle allowing external callers or signal handlers to stop a running [`BrokerServer`].
#[derive(Clone)]
pub struct BrokerShutdownHandle {
    shutdown: Arc<AtomicBool>,
    wakeup_fd: Arc<OwnedFd>,
}

impl BrokerShutdownHandle {
    /// Requests clean teardown of the broker server.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        sys::signal_eventfd(self.wakeup_fd.as_raw_fd());
    }
}

/// RAII cleanup guard ensuring every accepted connection (even pre-`Attach`) is removed
/// from `roles.streams` and accounted for on every return path.
struct ConnGuard {
    shared: Arc<BrokerShared>,
    conn_id: ConnId,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.shared.detach_connection(self.conn_id);
    }
}

/// Long-lived per-sandbox GPU device broker server.
pub struct BrokerServer {
    listener: UnixListener,
    shared: Arc<BrokerShared>,
    worker_handles: Vec<JoinHandle<()>>,
}

impl BrokerServer {
    /// Creates the shared parameter arena, binds the listening Unix socket, and starts the
    /// bounded ioctl worker pool and poll monitor using [`RealIoctlExecutor`].
    pub fn bind(config: BrokerConfig) -> Result<Self> {
        Self::bind_with_executor(config, Arc::new(RealIoctlExecutor))
    }

    /// Binds a [`BrokerServer`] using a custom [`IoctlExecutor`] (primarily for tests).
    pub fn bind_with_executor(
        config: BrokerConfig,
        executor: Arc<dyn IoctlExecutor>,
    ) -> Result<Self> {
        if config.workers == 0 {
            return Err(BrokerError::InvalidArgument(
                "broker requires at least 1 worker thread".into(),
            ));
        }
        if config.max_ioctl_param_len == 0 {
            return Err(BrokerError::InvalidArgument(
                "max_ioctl_param_len must be non-zero".into(),
            ));
        }
        if config.reply_send_timeout.is_zero() {
            return Err(BrokerError::InvalidArgument(
                "reply_send_timeout must be non-zero".into(),
            ));
        }

        let shared = Arc::new(BrokerShared::new(config, executor)?);
        let socket_path = &shared.config.socket_path;
        let listener = UnixListener::bind(socket_path).map_err(|e| {
            let errno = e.raw_os_error().unwrap_or(libc::EIO);
            BrokerError::from_errno(errno, "UnixListener::bind")
        })?;
        // Restrict listening socket permissions to owner-only (`0o600`).
        if let Err(e) = fs::set_permissions(socket_path, Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(socket_path);
            let errno = e.raw_os_error().unwrap_or(libc::EIO);
            return Err(BrokerError::from_errno(errno, "chmod(socket)"));
        }
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(socket_path);
            return Err(e.into());
        }

        let mut worker_handles = Vec::with_capacity(shared.config.workers);
        for idx in 0..shared.config.workers {
            let s = Arc::clone(&shared);
            match thread::Builder::new()
                .name(format!("gpuio-worker-{idx}"))
                .spawn(move || ioctl_worker_loop(&s))
            {
                Ok(h) => worker_handles.push(h),
                Err(e) => {
                    // Clean up already-spawned workers and unlink socket on partial-init failure.
                    shared.trigger_shutdown();
                    for h in worker_handles {
                        let _ = h.join();
                    }
                    let _ = fs::remove_file(&shared.config.socket_path);
                    return Err(BrokerError::Internal(format!(
                        "failed to spawn worker {idx}: {e}"
                    )));
                }
            }
        }

        Ok(Self {
            listener,
            shared,
            worker_handles,
        })
    }

    /// Returns the listening socket path.
    pub fn socket_path(&self) -> &Path {
        &self.shared.config.socket_path
    }

    /// Returns the fixed shared parameter arena base virtual address.
    pub fn arena_base(&self) -> u64 {
        self.shared.arena.base()
    }

    /// Returns the shared parameter arena size in bytes.
    pub fn arena_size(&self) -> usize {
        self.shared.arena.size()
    }

    /// Returns a handle that can trigger clean server shutdown from another thread.
    pub fn shutdown_handle(&self) -> BrokerShutdownHandle {
        BrokerShutdownHandle {
            shutdown: Arc::clone(&self.shared.shutdown),
            wakeup_fd: Arc::clone(&self.shared.shutdown_fd),
        }
    }

    /// Runs the broker accept loop until last-detach teardown or explicit shutdown.
    ///
    /// Joins all worker and connection threads, unmaps transient mappings, closes the host
    /// file descriptors of the table, and removes the listening socket file before returning.
    /// A stale-reply thread may outlive the server until its last send completes or times out.
    pub fn run(mut self) -> Result<()> {
        let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
        let listener_raw = self.listener.as_raw_fd();
        let shutdown_raw = self.shared.shutdown_fd.as_raw_fd();

        while !self.shared.shutdown.load(Ordering::Acquire) {
            let (rev_listen, _) = match sys::poll_two(listener_raw, shutdown_raw) {
                Ok(r) => r,
                Err(_) => break,
            };
            if self.shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            if (rev_listen & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let shared = Arc::clone(&self.shared);
                            let conn_id =
                                ConnId(shared.next_conn_id.fetch_add(1, Ordering::Relaxed));
                            if let Ok(h) = thread::Builder::new()
                                .name(format!("gpuio-conn-{}", conn_id.0))
                                .spawn(move || handle_connection(shared, conn_id, stream))
                            {
                                conn_handles.push(h);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            // Reap finished connection threads to avoid unbounded handle growth across upgrades.
            conn_handles.retain(|h| !h.is_finished());
        }

        // Teardown sequence: close active ring & all streams (including pre-Attach), join
        // workers and connection handlers, release transient mappings & host FDs, unlink socket.
        self.shared.trigger_shutdown();
        for h in self.worker_handles.drain(..) {
            let _ = h.join();
        }
        for h in conn_handles {
            let _ = h.join();
        }
        {
            let mut mappings = self
                .shared
                .mappings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            mappings.clear();
        }
        {
            let mut fds = self.shared.fds.write().unwrap_or_else(|e| e.into_inner());
            for (&bfd, tracked) in fds.iter() {
                self.shared.poll.remove(bfd, tracked.raw_fd());
            }
            fds.clear();
        }
        let _ = fs::remove_file(&self.shared.config.socket_path);
        Ok(())
    }
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        // Ensure clean shutdown if dropped without calling `run()`.
        if !self.worker_handles.is_empty() {
            self.shared.trigger_shutdown();
            for h in self.worker_handles.drain(..) {
                let _ = h.join();
            }
            let _ = fs::remove_file(&self.shared.config.socket_path);
        }
    }
}

fn ioctl_worker_loop(shared: &BrokerShared) {
    let mut scratch = None;
    while !shared.shutdown.load(Ordering::Acquire) {
        // 1. Drain any UDS-fallback ioctl job first.
        if let Some((uds_job, running)) = shared.workers.pop_uds_job() {
            let res = shared.execute_ioctl(uds_job.req, &mut scratch);
            drop(running);
            let resp = match res {
                Ok(res) => Response::Ioctl(res),
                Err(err) => Response::from_error(&err),
            };
            let _ = send_reply(&uds_job.writer, uds_job.correlation_id, &resp, &[]);
            continue;
        }

        // 2. Grab current active SHM ring (if an Active warden is attached).
        let ring = {
            let mut guard = shared
                .workers
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }
                if !guard.uds_queue.is_empty() {
                    break None;
                }
                if let Some(r) = &guard.active_ring
                    && !r.is_revoked()
                {
                    break Some(Arc::clone(r));
                }
                guard = shared
                    .workers
                    .cv
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some(ring) = ring else {
            continue;
        };

        // 3. Service lock-free SHM ring slots directly until locally revoked or UDS job arrives.
        while !shared.shutdown.load(Ordering::Acquire) && !ring.is_revoked() {
            if shared.workers.has_uds_jobs.load(Ordering::SeqCst) {
                break;
            }
            if let Some(job) = ring.try_claim() {
                let res = if let Some(_running) = shared.workers.start_ring_ioctl(&ring) {
                    shared.execute_ioctl(job.request(), &mut scratch)
                } else {
                    Err(BrokerError::NotActive)
                };
                job.complete(res);
                continue;
            }
            ring.wait_for_work(|| {
                shared.shutdown.load(Ordering::SeqCst)
                    || shared.workers.has_uds_jobs.load(Ordering::SeqCst)
            });
        }
    }
}

fn send_reply(
    writer: &ReplyWriter,
    correlation_id: u64,
    resp: &Response,
    fds: &[RawFd],
) -> Result<()> {
    let mut guard = writer.stream.lock().unwrap_or_else(|e| e.into_inner());
    let stream = guard.as_ref().ok_or(BrokerError::Closed)?;
    let result = resp
        .encode(correlation_id, fds.len())
        .and_then(|(hdr, payload)| {
            sys::send_with_fds(
                stream.as_raw_fd(),
                &hdr.encode(),
                &payload,
                fds,
                Some(writer.within),
            )
        });
    if result.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        *guard = None;
    }
    result
}

fn handle_connection(shared: Arc<BrokerShared>, conn_id: ConnId, stream: UnixStream) {
    let stream = Arc::new(stream);

    // Register stream immediately under `roles.lock()` so a concurrent shutdown always
    // unblocks pre-`Attach` connections instead of hanging `conn_handles.join()`.
    {
        let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
        if shared.shutdown.load(Ordering::SeqCst) {
            return;
        }
        roles.streams.insert(conn_id, Arc::clone(&stream));
    }
    let _conn_guard = ConnGuard {
        shared: Arc::clone(&shared),
        conn_id,
    };

    let writer = Arc::new(ReplyWriter {
        stream: Mutex::new(Some(Arc::clone(&stream))),
        within: shared.config.reply_send_timeout,
    });
    let mut reader = UdsFrameReader::new(stream.as_raw_fd());

    // Step 1: First message MUST be `Attach` (Active or Standby) at PROTOCOL_VERSION.
    let (hdr, payload, _fds) = match reader.recv_frame() {
        Ok(frame) => frame,
        Err(_) => return,
    };
    let req = match Request::decode(&hdr, &payload) {
        Ok(r) => r,
        Err(err) => {
            let _ = send_reply(
                &writer,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    };

    match req {
        Request::Attach { role } => {
            let attach_res: Result<(AttachReply, Option<Arc<IoctlRing>>)> = (|| {
                let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                match role {
                    AttachRole::Active => {
                        if roles.active.is_some() {
                            return Err(BrokerError::AlreadyActive);
                        }
                        if roles.commit_pending {
                            return Err(BrokerError::Busy);
                        }
                        let ring = shared.activate(&mut roles, conn_id)?;
                        let reply = AttachReply {
                            epoch: roles.epoch,
                            role: WardenRole::Active,
                            arena_base: shared.arena.base(),
                            arena_size: shared.arena.size() as u64,
                            max_ioctl_param_len: shared.config.max_ioctl_param_len,
                            has_ring: true,
                        };
                        Ok((reply, Some(ring)))
                    }
                    AttachRole::Standby => {
                        if roles.standby.is_some() {
                            return Err(BrokerError::StandbyAlreadyAttached);
                        }
                        roles.has_ever_attached = true;
                        roles.standby = Some(conn_id);
                        let reply = AttachReply {
                            epoch: roles.epoch,
                            role: WardenRole::Standby,
                            arena_base: shared.arena.base(),
                            arena_size: shared.arena.size() as u64,
                            max_ioctl_param_len: shared.config.max_ioctl_param_len,
                            has_ring: false,
                        };
                        Ok((reply, None))
                    }
                }
            })();

            match attach_res {
                Ok((reply, maybe_ring)) => {
                    let arena_raw = shared.arena.fd().as_raw_fd();
                    let send_res = if let Some(ring) = &maybe_ring {
                        send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw, ring.fd().as_raw_fd()],
                        )
                    } else {
                        send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw],
                        )
                    };
                    if send_res.is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    );
                    return;
                }
            }
        }
        _ => {
            let err = BrokerError::Protocol("first request must be Attach".into());
            let _ = send_reply(
                &writer,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    }

    // Write end of this connection's readiness pipe (`PollNotifier`), closed when it ends.
    let mut notifier: Option<Arc<OwnedFd>> = None;

    // Step 2: Main control loop for this attached warden connection.
    loop {
        let (hdr, payload, mut fds) = match reader.recv_frame() {
            Ok(frame) => frame,
            Err(_) => break,
        };

        let req = match Request::decode(&hdr, &payload) {
            Ok(r) => r,
            Err(err) => {
                let _ = send_reply(
                    &writer,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                );
                break;
            }
        };

        match req {
            Request::Attach { .. } => {
                let err = BrokerError::Protocol("connection already attached".into());
                if send_reply(
                    &writer,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                )
                .is_err()
                {
                    break;
                }
            }
            Request::Ping { nonce } => {
                let epoch = shared.roles.lock().unwrap_or_else(|e| e.into_inner()).epoch;
                if send_reply(
                    &writer,
                    hdr.correlation_id,
                    &Response::Pong { nonce, epoch },
                    &[],
                )
                .is_err()
                {
                    break;
                }
            }
            Request::GetState => {
                let snap = shared.snapshot_state(conn_id);
                if send_reply(&writer, hdr.correlation_id, &Response::State(snap), &[]).is_err() {
                    break;
                }
            }
            Request::Detach => {
                let _ = send_reply(&writer, hdr.correlation_id, &Response::Ok, &[]);
                break;
            }
            Request::CommitActive => match shared.commit_active(conn_id, notifier.clone()) {
                Ok((reply, new_ring)) => {
                    if send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::Commit(reply),
                        &[new_ring.fd().as_raw_fd()],
                    )
                    .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    if send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            },
            Request::OpenDevice { path, flags } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.open_device(&path, flags))
                    {
                        Ok(fd) => Response::Fd(fd),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::CloseFd { fd } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.close_fd(fd))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::Ioctl {
                fd,
                request,
                arena_offset,
                arena_len,
                flags,
                patches,
            } => {
                let enqueue_res = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    shared.check_active_role(conn_id).and_then(|epoch| {
                        let job = UdsIoctlJob {
                            epoch,
                            req: IoctlJobRequest {
                                fd,
                                request,
                                arena_offset,
                                arena_len,
                                flags,
                                patches,
                            },
                            correlation_id: hdr.correlation_id,
                            writer: Arc::clone(&writer),
                        };
                        shared.workers.enqueue_uds_job(job)
                    })
                };
                if let Err(err) = enqueue_res
                    && send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    )
                    .is_err()
                {
                    break;
                }
            }
            Request::ImportFd { flags } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared.check_active_role(conn_id).and_then(|_| {
                        let fd = fds.pop().ok_or_else(|| {
                            BrokerError::InvalidArgument(
                                "ImportFd missing attached SCM_RIGHTS fd".into(),
                            )
                        })?;
                        shared.import_fd(fd, flags)
                    }) {
                        Ok(bfd) => Response::Fd(bfd),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::ExportFd { fd } => {
                // Allowed for Active and Standby (read-only inspection); rejected for Demoted.
                let lookup_res = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    let role = {
                        let roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                        roles.role_of(conn_id)
                    };
                    match role {
                        Some(WardenRole::Active | WardenRole::Standby) => shared.get_fd(fd),
                        Some(WardenRole::Demoted) | None => Err(BrokerError::NotActive),
                    }
                };
                match lookup_res {
                    Ok(tracked) => {
                        if send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::FdExported(fd),
                            &[tracked.raw_fd()],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::from_error(&err),
                            &[],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Request::MapTransient {
                fd,
                offset,
                len,
                prot,
            } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.map_transient(fd, offset, len, prot))
                    {
                        Ok(info) => Response::TransientMapped(info),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::MapTransientScatter { prot, runs } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.map_transient_scatter(&runs, prot))
                    {
                        Ok(info) => Response::TransientMapped(info),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::UnmapTransient { mapping_id } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.unmap_transient(mapping_id))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::ArmPoll { fd, events } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.arm_poll(fd, events))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::TakePollLatch { fd } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.take_poll_latch(fd))
                    {
                        Ok(latch) => Response::PollLatched(latch),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::PollNotifier => {
                let res = if notifier.is_some() {
                    Err(BrokerError::InvalidArgument(
                        "PollNotifier already taken on this connection".into(),
                    ))
                } else {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    sys::create_notify_pipe().and_then(|(read, write)| {
                        let write = Arc::new(write);
                        let roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                        match roles.role_of(conn_id) {
                            Some(WardenRole::Active) => {
                                shared.poll.set_notifier(Some(Arc::clone(&write)));
                            }
                            Some(WardenRole::Standby) => {}
                            Some(WardenRole::Demoted) | None => return Err(BrokerError::NotActive),
                        }
                        notifier = Some(write);
                        Ok(read)
                    })
                };
                let sent = match res {
                    Ok(read) => send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::PollNotifier,
                        &[read.as_raw_fd()],
                    ),
                    Err(err) => send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    ),
                };
                if sent.is_err() {
                    break;
                }
            }
        }
    }
    if let Some(pipe) = &notifier {
        shared.poll.clear_notifier(pipe);
    }
}
