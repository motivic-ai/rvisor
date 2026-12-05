//! Listening Unix domain socket control server for `rvisor-warden`.
//!
//! A warden binds one listening Unix socket and **never** connects out; the
//! worker (and future M2 exec/PTY clients) connects to it and speaks framed
//! [`RuntimeControlMessage`] messages.

mod connection;
mod dispatch;
mod handle;
mod rollback;
mod state;
#[cfg(all(test, target_os = "linux"))]
mod tests;
pub mod wave4;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitRecord, RuntimeControlMessage, RuntimeExec, RuntimeExecResult, RuntimeExecStart,
    RuntimeFsRequest, RuntimeMaintenanceNotice, RuntimeSnapshot, RuntimeSnapshotCommitted,
    RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeStatus, RuntimeTerminate,
};

use crate::error::ControlError;
use crate::frame::DEFAULT_MAX_FRAME_PAYLOAD_LEN;
use crate::lease::LeaseFence;

use connection::{accept_loop, bind_unix_listener};
use state::{BackgroundThreads, LifecycleState, ServerState, Shared};

pub use handle::ControlHandle;
pub use rollback::{PendingRollback, RollbackCommitted, RollbackReply, RollbackRequest};
pub use wave4::{Wave4FsDiffCommand, Wave4FsDiffEntry, Wave4FsDiffRequest, Wave4FsDiffResult};

const DEFAULT_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_CLIENTS: usize = 16;

/// Configuration options for [`WardenControlServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenControlConfig {
    /// Maximum payload length (in bytes) accepted for incoming frames.
    pub max_payload_len: usize,
    /// Once a frame's first byte has arrived, no read for the rest of it starts after this
    /// long; a read already waiting ends at the socket's receive timeout (100 ms at most).
    ///
    /// Idle connections between frames do not time out.
    pub frame_read_timeout: Duration,
    /// Write timeout applied to outgoing frames so a stalled client cannot block the warden.
    pub write_timeout: Duration,
    /// Maximum number of concurrently connected control clients.
    pub max_clients: usize,
    /// Maximum number of queued runtime commands (`Exec*`, `Fs*`, `Snapshot`, and
    /// `NotifyMaintenance`) waiting across all clients.
    pub max_pending_commands: usize,
    /// Optional per-connection `SO_SNDBUF` size (in bytes) applied to accepted client sockets
    /// on Linux; `None` leaves the host's default buffer size untouched.
    ///
    /// Linux doubles the requested byte count to account for kernel bookkeeping overhead and
    /// clamps the result below to its socket minimum and above to `net.core.wmem_max`, so the
    /// configured value must not be read as the exact effective send-buffer budget.
    pub send_buffer_size: Option<usize>,
}

impl Default for WardenControlConfig {
    fn default() -> Self {
        Self {
            max_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            frame_read_timeout: DEFAULT_FRAME_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            max_clients: DEFAULT_MAX_CLIENTS,
            max_pending_commands: 256,
            send_buffer_size: None,
        }
    }
}

/// Lifecycle commands delivered from connected control clients to the warden runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCommand {
    /// Cold-boot the sandbox using the provided spec/image blobs and lease fence.
    StartColdBoot(RuntimeStartColdBoot),
    /// Terminate the sandbox (SIGTERM, followed by hard kill after `grace_ms`).
    Terminate(RuntimeTerminate),
    /// Restore or clone the sandbox from a snapshot manifest and lease fence.
    StartFromManifest(RuntimeStartFromManifest),
    /// Run a new program in the active guest and reply on the requesting connection.
    Exec {
        request: RuntimeExec,
        admitted_at: Instant,
        client_id: u64,
        correlation_id: u64,
    },
    /// Take a live snapshot; answer with [`ControlHandle::notify_snapshot_result`].
    Snapshot {
        request: RuntimeSnapshot,
        client_id: u64,
        correlation_id: u64,
    },
    /// Update the guest console terminal window size (`rows`, `cols`).
    ConsoleResize { rows: u16, cols: u16 },
    /// Deliver a maintenance or graceful-exit notice to the running sandbox (`#2903`).
    NotifyMaintenance {
        notice: RuntimeMaintenanceNotice,
        client_id: u64,
        correlation_id: u64,
    },
    /// Start a managed streaming/background guest exec session (`#2894`).
    ExecStart {
        request: RuntimeExecStart,
        admitted_at: Instant,
        client_id: u64,
        correlation_id: u64,
    },
    /// Poll the status of a managed guest exec session (`#2894`).
    ExecPoll {
        exec_id: u64,
        client_id: u64,
        correlation_id: u64,
    },
    /// Read a slice of buffered stdout/stderr from a managed guest exec session (`#2894`).
    ExecOutput {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
        client_id: u64,
        correlation_id: u64,
    },
    /// Signal a running managed guest exec session (`#2894`).
    ExecKill {
        exec_id: u64,
        signo: i32,
        client_id: u64,
        correlation_id: u64,
    },
    /// Subscribe a control connection to live output/completion events for `exec_id` (`#2894`).
    ExecSubscribe {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        client_id: u64,
        correlation_id: u64,
    },
    /// Direct sandbox filesystem request (`#2893`).
    FsRequest {
        request: RuntimeFsRequest,
        client_id: u64,
        correlation_id: u64,
    },
    /// Data chunk for an open filesystem write stream (`#2893`).
    FsWriteChunk {
        stream_id: u64,
        data: Vec<u8>,
        finish: bool,
        client_id: u64,
        correlation_id: u64,
    },
    /// Abort an open filesystem write stream (`#2893`).
    FsWriteAbort {
        stream_id: u64,
        client_id: u64,
        correlation_id: u64,
    },
    /// Close an active filesystem watch (`#2893`).
    FsWatchClose {
        watch_id: u64,
        client_id: u64,
        correlation_id: u64,
    },
}

impl ControlCommand {
    /// Whether this command was admitted against `max_pending_commands`.
    const fn counts_toward_pending_limit(&self) -> bool {
        match self {
            Self::StartColdBoot(_)
            | Self::Terminate(_)
            | Self::StartFromManifest(_)
            | Self::ConsoleResize { .. } => false,
            Self::Exec { .. }
            | Self::Snapshot { .. }
            | Self::NotifyMaintenance { .. }
            | Self::ExecStart { .. }
            | Self::ExecPoll { .. }
            | Self::ExecOutput { .. }
            | Self::ExecKill { .. }
            | Self::ExecSubscribe { .. }
            | Self::FsRequest { .. }
            | Self::FsWriteChunk { .. }
            | Self::FsWriteAbort { .. }
            | Self::FsWatchClose { .. } => true,
        }
    }
}

/// Wakeup callback invoked when a control command is queued or the server shuts down.
pub type CommandWaker = Arc<dyn Fn() + Send + Sync>;

/// Listening Unix domain socket control server for `rvisor-warden`.
///
/// Binds `--control-socket <path>` cleanly (never connecting out), serves
/// framed [`RuntimeControlMessage`] requests across worker disconnects and
/// reconnections, delivers runtime commands over a channel, and removes the
/// socket path cleanly on drop.
pub struct WardenControlServer {
    socket_path: PathBuf,
    shared: Arc<Shared>,
    cmd_rx: Mutex<mpsc::Receiver<ControlCommand>>,
    wave4_fs_diff_rx: Mutex<mpsc::Receiver<Wave4FsDiffCommand>>,
    rollback_rx: Mutex<mpsc::Receiver<PendingRollback>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    socket_removed: AtomicBool,
}

impl WardenControlServer {
    /// Bind a new listening Unix domain socket at `socket_path` with default settings.
    pub fn bind(socket_path: impl AsRef<Path>) -> Result<Self, ControlError> {
        Self::bind_with_config(socket_path, WardenControlConfig::default())
    }

    /// Bind a new listening Unix domain socket at `socket_path` with explicit configuration.
    pub fn bind_with_config(
        socket_path: impl AsRef<Path>,
        config: WardenControlConfig,
    ) -> Result<Self, ControlError> {
        if config.max_clients == 0 {
            return Err(ControlError::InvalidArgument(
                "max_clients must be at least 1",
            ));
        }

        let socket_path = socket_path.as_ref().to_path_buf();
        let listener = bind_unix_listener(&socket_path)?;

        if let Err(err) = listener.set_nonblocking(true) {
            drop(listener);
            let _ = fs::remove_file(&socket_path);
            return Err(ControlError::Io(err));
        }

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (wave4_fs_diff_tx, wave4_fs_diff_rx) = mpsc::channel();
        let (rollback_tx, rollback_rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            config,
            state: Mutex::new(ServerState {
                shutdown: false,
                pending_commands: 0,
                admission_closed: false,
                lifecycle: LifecycleState::Idle,
                guest_ready: false,
                last_terminate_corr_id: None,
                lease_fence: None,
                next_client_id: 1,
                clients: HashMap::new(),
                cmd_tx: Some(cmd_tx),
                wave4_fs_diff_tx: Some(wave4_fs_diff_tx),
                rollback_tx: Some(rollback_tx),
                command_waker: None,
            }),
            terminate_requested: AtomicBool::new(false),
            shutdown_mu: Mutex::new(false),
            shutdown_cvar: Condvar::new(),
            threads: Mutex::new(BackgroundThreads {
                closed: false,
                handles: Vec::new(),
            }),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_handle = match thread::Builder::new()
            .name("warden-ctrl-accept".into())
            .spawn(move || accept_loop(listener, accept_shared))
        {
            Ok(handle) => handle,
            Err(err) => {
                let _ = fs::remove_file(&socket_path);
                return Err(ControlError::Io(err));
            }
        };

        Ok(Self {
            socket_path,
            shared,
            cmd_rx: Mutex::new(cmd_rx),
            wave4_fs_diff_rx: Mutex::new(wave4_fs_diff_rx),
            rollback_rx: Mutex::new(rollback_rx),
            accept_thread: Mutex::new(Some(accept_handle)),
            socket_removed: AtomicBool::new(false),
        })
    }

    /// Return the bound listening Unix socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Return a cloneable [`ControlHandle`] for reporting lifecycle events from another thread.
    pub fn handle(&self) -> ControlHandle {
        ControlHandle::new(Arc::clone(&self.shared))
    }

    /// Return the current [`RuntimeStatus`] (`Idle`, `Running`, or `Exited`).
    pub fn status(&self) -> RuntimeStatus {
        self.handle().status()
    }

    /// See [`ControlHandle::terminate_requested`].
    pub fn terminate_requested(&self) -> bool {
        self.handle().terminate_requested()
    }

    /// Return the recorded [`ExitRecord`] once [`Self::notify_exited`] has been called.
    pub fn exit_record(&self) -> Option<ExitRecord> {
        self.handle().exit_record()
    }

    /// Return the monotonic [`LeaseFence`] anchored when `StartColdBoot` was received.
    pub fn lease_fence(&self) -> Option<LeaseFence> {
        self.handle().lease_fence()
    }

    /// Return the number of currently connected control clients.
    pub fn connected_clients(&self) -> usize {
        self.handle().connected_clients()
    }

    /// Block until the next [`ControlCommand`] arrives from a client, or return
    /// [`ControlError::Shutdown`] if the server shuts down.
    pub fn recv_command(&self) -> Result<ControlCommand, ControlError> {
        let rx = self.cmd_rx.lock().unwrap_or_else(|e| e.into_inner());
        rx.recv()
            .map(|cmd| self.command_taken(cmd))
            .map_err(|_| ControlError::Shutdown)
    }

    /// Block for up to `timeout` waiting for the next [`ControlCommand`].
    ///
    /// Returns `Ok(None)` if `timeout` elapses with no command, or
    /// [`ControlError::Shutdown`] if the server shuts down.
    pub fn recv_command_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ControlCommand>, ControlError> {
        let rx = self.cmd_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.recv_timeout(timeout) {
            Ok(cmd) => Ok(Some(self.command_taken(cmd))),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(ControlError::Shutdown),
        }
    }

    /// Non-blockingly poll for the next [`ControlCommand`].
    pub fn try_recv_command(&self) -> Result<Option<ControlCommand>, ControlError> {
        let rx = self.cmd_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(cmd) => Ok(Some(self.command_taken(cmd))),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(ControlError::Shutdown),
        }
    }

    /// Non-blockingly poll for the next Wave 4 [`Wave4FsDiffCommand`].
    pub fn try_recv_fs_diff(&self) -> Result<Option<Wave4FsDiffCommand>, ControlError> {
        let rx = self
            .wave4_fs_diff_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(cmd) => Ok(Some(cmd)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(ControlError::Shutdown),
        }
    }

    /// See [`ControlHandle::request_fs_diff`].
    pub fn request_fs_diff(
        &self,
        request: Wave4FsDiffRequest,
    ) -> Result<Wave4FsDiffResult, (i32, String)> {
        self.handle().request_fs_diff(request)
    }

    /// Non-blockingly poll for the next queued in-place [`PendingRollback`].
    pub fn try_recv_rollback(&self) -> Result<Option<PendingRollback>, ControlError> {
        let rx = self.rollback_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(req) => Ok(Some(req)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(ControlError::Shutdown),
        }
    }

    /// See [`ControlHandle::reset_guest_ready_for_rollback`].
    pub fn reset_guest_ready_for_rollback(&self) {
        self.handle().reset_guest_ready_for_rollback();
    }

    fn command_taken(&self, cmd: ControlCommand) -> ControlCommand {
        if cmd.counts_toward_pending_limit() {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending_commands -= 1;
        }
        cmd
    }

    /// Set or clear an optional wakeup callback invoked (outside internal locks) whenever
    /// a new [`ControlCommand`] is queued or the server shuts down.
    pub fn set_command_waker(&self, waker: Option<CommandWaker>) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.command_waker = waker;
    }

    /// See [`ControlHandle::close_admission`].
    pub fn close_admission(&self) {
        self.handle().close_admission();
    }

    /// Signal that the sandbox is live and reply [`RuntimeControlMessage::Ready`].
    pub fn notify_ready(&self) -> Result<(), ControlError> {
        self.handle().notify_ready()
    }

    /// Record guest application readiness and broadcast [`RuntimeControlMessage::GuestReady`].
    pub fn notify_guest_ready(&self) -> Result<(), ControlError> {
        self.handle().notify_guest_ready()
    }

    /// Signal that cold-boot startup failed before reaching [`RuntimeStatus::Running`].
    pub fn notify_start_failed(
        &self,
        code: i32,
        message: impl Into<String>,
    ) -> Result<(), ControlError> {
        self.handle().notify_start_failed(code, message)
    }

    /// Record the terminal [`ExitRecord`] and broadcast [`RuntimeControlMessage::Exited`]
    /// to all currently connected clients.
    pub fn notify_exited(&self, record: ExitRecord) -> Result<(), ControlError> {
        self.handle().notify_exited(record)
    }

    /// Answer a [`ControlCommand::Snapshot`] on the client connection that asked for it.
    pub fn notify_snapshot_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: Result<RuntimeSnapshotCommitted, (i32, String)>,
    ) -> Result<(), ControlError> {
        self.handle()
            .notify_snapshot_result(client_id, correlation_id, result)
    }

    /// Deliver the guest command's result exclusively to its originating connection.
    pub fn notify_exec_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: RuntimeExecResult,
    ) -> Result<(), ControlError> {
        self.handle()
            .notify_exec_result(client_id, correlation_id, result)
    }

    /// See [`ControlHandle::send_client_message`].
    pub fn send_client_message(
        &self,
        client_id: u64,
        correlation_id: u64,
        msg: &RuntimeControlMessage,
    ) -> Result<bool, ControlError> {
        self.handle()
            .send_client_message(client_id, correlation_id, msg)
    }

    /// See [`ControlHandle::reply_error`].
    pub fn reply_error(
        &self,
        client_id: u64,
        correlation_id: u64,
        code: i32,
        message: impl Into<String>,
    ) -> Result<bool, ControlError> {
        self.handle()
            .reply_error(client_id, correlation_id, code, message)
    }

    /// See [`ControlHandle::notify_maintenance_ack`].
    pub fn notify_maintenance_ack(
        &self,
        client_id: u64,
        correlation_id: u64,
    ) -> Result<bool, ControlError> {
        self.handle()
            .notify_maintenance_ack(client_id, correlation_id)
    }

    /// Stop accepting new clients, close active client connections, join all
    /// background threads, and remove the bound Unix socket path.
    ///
    /// Idempotent; also invoked automatically on [`Drop`].
    pub fn shutdown(&self) {
        let waker = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.cmd_tx = None;
            state.wave4_fs_diff_tx = None;
            state.rollback_tx = None;
            for entry in state.clients.values() {
                entry.conn.shutdown();
            }
            state.command_waker.take()
        };
        if let Some(waker) = waker {
            waker();
        }

        {
            let mut flag = self
                .shared
                .shutdown_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *flag = true;
            self.shared.shutdown_cvar.notify_all();
        }

        // Join accept thread first so no additional connection threads can be spawned.
        let accept_handle = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = accept_handle {
            let _ = handle.join();
        }

        // Join all connection and broadcast threads without holding any lock.
        let conn_handles = {
            let mut threads = self
                .shared
                .threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            threads.closed = true;
            std::mem::take(&mut threads.handles)
        };
        for handle in conn_handles {
            let _ = handle.join();
        }

        if !self.socket_removed.swap(true, Ordering::AcqRel) {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for WardenControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
