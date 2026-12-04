//! Lifecycle handle (`WorkerDataHandle`), Unix accept loop, and session permits.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_ring::{PeerCred, RingEndpoint, RingPair, peer_cred};

use crate::error::WorkerDataError;

use super::catalog::{DaemonShared, SocketOwner};
use super::session::serve_session;
use super::{DEFAULT_SHUTDOWN_TIMEOUT, WorkerDataDaemon, WorkerDataSnapshot, WorkerDataStats};

/// Socket timeout applied only during the initial Unix-socket `RingPair` `SCM_RIGHTS` handshake.
const HANDSHAKE_SOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// RAII handle to a running [`WorkerDataDaemon`].
///
/// Stops the accept listener, signals all session threads to exit, removes the bound Unix socket
/// file (only if its on-disk inode still matches this daemon's bound socket and it was not handed
/// over), and joins every spawned thread cleanly on [`Drop`].
pub struct WorkerDataHandle {
    daemon: WorkerDataDaemon,
    socket_owner: Mutex<Option<SocketOwner>>,
    listener: Mutex<Option<UnixListener>>,
    listener_thread: Mutex<Option<JoinHandle<()>>>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl fmt::Debug for WorkerDataHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sock = self.socket_path();
        f.debug_struct("WorkerDataHandle")
            .field("socket_path", &sock)
            .field("stats", &self.daemon.stats())
            .finish()
    }
}

impl WorkerDataHandle {
    pub(super) fn new(
        daemon: WorkerDataDaemon,
        socket_owner: Option<SocketOwner>,
        listener: Option<UnixListener>,
        listener_thread: Option<JoinHandle<()>>,
        session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    ) -> Self {
        Self {
            daemon,
            socket_owner: Mutex::new(socket_owner),
            listener: Mutex::new(listener),
            listener_thread: Mutex::new(listener_thread),
            session_threads,
        }
    }

    /// Access the underlying [`WorkerDataDaemon`].
    pub fn daemon(&self) -> &WorkerDataDaemon {
        &self.daemon
    }

    /// Bound Unix domain socket path, if started via [`WorkerDataDaemon::start_unix`] or
    /// [`WorkerDataDaemon::bind_with_listener`] with a path (and not yet detached/handed over).
    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|o| o.path.clone())
    }

    /// Disarm socket-path unlinking on shutdown/drop, returning the previously owned path (if any).
    ///
    /// Call this before shutting down a draining `vN` daemon when a successor `v(N+1)` owns the
    /// same socket path.
    pub fn detach_socket_path(&self) -> Option<PathBuf> {
        self.socket_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map(|o| o.path)
    }

    /// Hand over the active [`UnixListener`] FD (cloned) and socket path to a side-by-side
    /// successor `v(N+1)`, disarming socket-path unlinking on this `vN` handle so shutting down
    /// `vN` can never delete the handed-over socket.
    pub fn handover(&self) -> Result<(UnixListener, Option<PathBuf>), WorkerDataError> {
        let guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        let listener = guard.as_ref().ok_or(WorkerDataError::Closed)?;
        let listener_clone = listener.try_clone()?;
        let path = self.detach_socket_path();
        Ok((listener_clone, path))
    }

    /// Export a complete portable [`WorkerDataSnapshot`] of all local Rings and Queues.
    pub fn export_state(&self) -> WorkerDataSnapshot {
        self.daemon.export_state()
    }

    /// Atomically import a [`WorkerDataSnapshot`] into this running daemon.
    pub fn import_state(&self, snapshot: WorkerDataSnapshot) -> Result<(), WorkerDataError> {
        self.daemon.import_state(snapshot)
    }

    /// Block until `stop` becomes `true` (or shutdown is triggered), then perform a clean bounded
    /// drain and shutdown.
    pub fn serve_until(&self, stop: &AtomicBool) {
        let sleep_step = self
            .daemon
            .shared
            .config
            .session_poll_interval
            .clamp(Duration::from_millis(1), Duration::from_millis(25));
        while !stop.load(Ordering::Acquire) && !self.daemon.shared.shutdown.load(Ordering::Acquire)
        {
            thread::sleep(sleep_step);
        }
        self.shutdown();
    }

    /// Attach a pre-established [`RingEndpoint`] (e.g. from [`RingPair::create`]) directly to this
    /// running daemon on a tracked session thread.
    pub fn attach_endpoint(&self, endpoint: RingEndpoint) -> Result<(), WorkerDataError> {
        let shared = Arc::clone(&self.daemon.shared);
        if shared.shutdown.load(Ordering::Acquire) {
            return Err(WorkerDataError::Closed);
        }
        reap_finished_sessions(&self.session_threads);
        let Some(permit) = shared.try_acquire_session_slot() else {
            return Err(WorkerDataError::InvalidRequest(format!(
                "max concurrent sessions ({}) reached",
                shared.config.max_sessions
            )));
        };
        let handle = thread::Builder::new()
            .name("worker-data-sess".into())
            .spawn(move || serve_session(shared, endpoint, permit))?;
        push_session_handle(&self.session_threads, handle);
        Ok(())
    }

    /// Return current daemon statistics.
    pub fn stats(&self) -> WorkerDataStats {
        self.daemon.stats()
    }

    /// Stop the listener and all active sessions cleanly, unlinking the Unix socket only if its
    /// on-disk inode still matches this daemon's bound socket, and joining every thread within
    /// [`DEFAULT_SHUTDOWN_TIMEOUT`]. Idempotent.
    pub fn shutdown(&self) {
        let _ = self.shutdown_with_timeout(DEFAULT_SHUTDOWN_TIMEOUT);
    }

    /// Stop the listener and all active sessions cleanly, joining every thread within `timeout`.
    ///
    /// Returns `true` if the listener and all session threads exited and were joined within
    /// `timeout`, or `false` if any thread was still running when `timeout` elapsed. Idempotent.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.daemon.shared.shutdown.store(true, Ordering::SeqCst);
        let deadline = Instant::now().checked_add(timeout);

        // Release our cloned listener FD and claim socket ownership atomically under the same
        // lock ordering (`listener` -> `socket_owner`) as `handover()` so a concurrent handover
        // cannot lose its socket to unlink.
        let owned_sock = {
            let mut listener_guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
            let _ = listener_guard.take();
            self.socket_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };

        let mut all_joined = true;

        let listener_handle = self
            .listener_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = listener_handle
            && let Some(unfinished) = try_join_handle_bounded(handle, deadline)
        {
            *self
                .listener_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(unfinished);
            all_joined = false;
        }

        // Inode-safe unlink: only remove the socket path if it still refers to the exact
        // `(st_dev, st_ino)` bound by this daemon (and was not detached/handed over).
        if let Some(owned) = owned_sock
            && let Some((expected_dev, expected_ino)) = owned.inode
            && let Ok(meta) = fs::symlink_metadata(&owned.path)
            && meta.dev() == expected_dev
            && meta.ino() == expected_ino
        {
            let _ = fs::remove_file(&owned.path);
        }

        let mut handles = std::mem::take(
            &mut *self
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let mut remaining = Vec::new();
        while let Some(h) = handles.pop() {
            if let Some(unfinished) = try_join_handle_bounded(h, deadline) {
                remaining.push(unfinished);
                all_joined = false;
            }
        }
        if !remaining.is_empty() {
            self.session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(remaining);
        }
        all_joined
    }
}

fn try_join_handle_bounded(
    handle: JoinHandle<()>,
    deadline: Option<Instant>,
) -> Option<JoinHandle<()>> {
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return None;
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Some(handle);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

impl Drop for WorkerDataHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reap_finished_sessions(threads: &Mutex<Vec<JoinHandle<()>>>) {
    let mut guard = threads.lock().unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    while i < guard.len() {
        if guard[i].is_finished() {
            let finished = guard.swap_remove(i);
            let _ = finished.join();
        } else {
            i += 1;
        }
    }
}

fn push_session_handle(threads: &Mutex<Vec<JoinHandle<()>>>, handle: JoinHandle<()>) {
    let mut guard = threads.lock().unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    while i < guard.len() {
        if guard[i].is_finished() {
            let finished = guard.swap_remove(i);
            let _ = finished.join();
        } else {
            i += 1;
        }
    }
    guard.push(handle);
}

pub(super) fn accept_unix_loop(
    listener: UnixListener,
    shared: Arc<DaemonShared>,
    sessions: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    let idle_sleep = shared
        .config
        .session_poll_interval
        .clamp(Duration::from_millis(1), Duration::from_millis(5));

    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                reap_finished_sessions(&sessions);
                let Some(permit) = shared.try_acquire_session_slot() else {
                    drop(stream);
                    continue;
                };
                if stream.set_nonblocking(false).is_err() {
                    drop(permit);
                    drop(stream);
                    continue;
                }

                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("worker-data-unix-sess".into())
                    .spawn(move || {
                        let _ = stream.set_read_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));
                        let _ = stream.set_write_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));

                        // Authenticate connecting peer credentials via `SO_PEERCRED` before
                        // allocating shared-memory rings. Default to same-UID when no custom
                        // validator is configured.
                        let Ok(cred) = peer_cred(&stream) else {
                            return;
                        };
                        let cred_check = match &conn_shared.config.peer_cred_validator {
                            Some(validator) => validator(cred),
                            None => validate_peer_cred_same_uid(
                                cred,
                                rustix::process::geteuid().as_raw(),
                            ),
                        };
                        if cred_check.is_err() {
                            return;
                        }

                        // Daemon creates the sealed `RingPair` with daemon-enforced size quotas
                        // and passes the client half's 6 fds over `SCM_RIGHTS`.
                        let mut ring_config = conn_shared.config.ring_config;
                        ring_config.req.spin = conn_shared.config.ring_spin_policy;
                        ring_config.resp.spin = conn_shared.config.ring_spin_policy;
                        let Ok(endpoint) = RingPair::send_to_peer(&stream, ring_config) else {
                            return;
                        };
                        // Clear handshake timeouts and immediately drop the duplicate Unix socket
                        // FD (RingEndpoint already owns its companion clone) so sessions never
                        // leak an extra FD.
                        let _ = stream.set_read_timeout(None);
                        let _ = stream.set_write_timeout(None);
                        drop(stream);

                        serve_session(conn_shared, endpoint, permit);
                    })
                {
                    push_session_handle(&sessions, handle);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                reap_finished_sessions(&sessions);
                thread::sleep(idle_sleep);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(idle_sleep);
            }
        }
    }
}

pub(super) struct SessionPermit {
    pub(super) shared: Arc<DaemonShared>,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        self.shared.active_sessions.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Default `SO_PEERCRED` peer check enforced when `WorkerDataConfig::peer_cred_validator` is
/// `None`: rejects any local peer whose effective UID does not match `expected_uid`.
pub(super) fn validate_peer_cred_same_uid(cred: PeerCred, expected_uid: u32) -> Result<(), String> {
    if cred.uid == expected_uid {
        Ok(())
    } else {
        Err(format!(
            "peer uid {} does not match daemon euid {expected_uid}",
            cred.uid
        ))
    }
}

#[cfg(test)]
#[path = "handle_test.rs"]
mod tests;
