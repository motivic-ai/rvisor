//! Listening Unix domain socket control server for `rvisor-warden`.
//!
//! A warden binds one listening Unix socket and **never** connects out; the
//! worker (and future M2 exec/PTY clients) connects to it and speaks framed
//! [`WardenControlMessage`] messages.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitRecord, FrameHeader, WardenControlMessage, WardenExec, WardenExecResult, WardenSnapshot,
    WardenSnapshotCommitted, WardenStartColdBoot, WardenStartFromManifest, WardenStatus,
    WardenTerminate,
};

use crate::error::{ControlError, FrameError, error_codes};
use crate::frame::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame_cancellable};
use crate::lease::LeaseFence;

const DEFAULT_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_CLIENTS: usize = 16;
const MAX_READ_POLL_SLICE: Duration = Duration::from_millis(100);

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
    /// Maximum number of Exec and Snapshot commands waiting for the runtime across all clients.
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
#[non_exhaustive]
pub enum ControlCommand {
    /// Cold-boot the sandbox using the provided spec/image blobs and lease fence.
    StartColdBoot(WardenStartColdBoot),
    /// Terminate the sandbox (SIGTERM, followed by hard kill after `grace_ms`).
    Terminate(WardenTerminate),
    /// Restore or clone the sandbox from a snapshot manifest and lease fence.
    StartFromManifest(WardenStartFromManifest),
    /// Run a new program in the active guest and reply on the requesting connection.
    Exec {
        request: WardenExec,
        admitted_at: Instant,
        client_id: u64,
        correlation_id: u64,
    },
    /// Take a live snapshot; answer with [`ControlHandle::notify_snapshot_result`].
    Snapshot {
        request: WardenSnapshot,
        client_id: u64,
        correlation_id: u64,
    },
    /// Update the guest console terminal window size (`rows`, `cols`).
    ConsoleResize { rows: u16, cols: u16 },
}

/// Cloneable handle for reporting warden lifecycle transitions from any runtime thread.
#[derive(Clone)]
pub struct ControlHandle {
    shared: Arc<Shared>,
}

impl ControlHandle {
    /// Return the current [`WardenStatus`] (`Idle`, `Running`, or `Exited`).
    pub fn status(&self) -> WardenStatus {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lifecycle.status()
    }

    /// Whether a `Terminate` has been accepted, even if its command is still queued.
    /// Takes no lock.
    pub fn terminate_requested(&self) -> bool {
        self.shared.terminate_requested.load(Ordering::Acquire)
    }

    /// Stop admitting Exec and Snapshot while the runtime drains commands before exit.
    /// Has no effect before Ready or after Exited.
    pub fn close_admission(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(state.lifecycle, LifecycleState::Running) {
            state.admission_closed = true;
        }
    }

    /// Return the recorded [`ExitRecord`] once [`Self::notify_exited`] has been called.
    pub fn exit_record(&self) -> Option<ExitRecord> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.lifecycle {
            LifecycleState::Exited { record } => Some(record),
            _ => None,
        }
    }

    /// Return the monotonic [`LeaseFence`] anchored when `StartColdBoot` was received.
    pub fn lease_fence(&self) -> Option<LeaseFence> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lease_fence
    }

    /// Return the number of currently connected control clients.
    pub fn connected_clients(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.len()
    }

    /// Transition the warden from cold-boot startup to [`WardenStatus::Running`] and
    /// reply [`WardenControlMessage::Ready`] to the client that sent `StartColdBoot`
    /// (preserving its `correlation_id`).
    pub fn notify_ready(&self) -> Result<(), ControlError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (start_client_id, start_correlation_id) = match state.lifecycle {
            LifecycleState::Starting {
                start_client_id,
                start_correlation_id,
            } => (start_client_id, start_correlation_id),
            _ => {
                return Err(ControlError::InvalidState {
                    expected: "Starting",
                    actual: state.lifecycle.status(),
                });
            }
        };

        let frame = WardenControlMessage::Ready.encode_frame(start_correlation_id)?;
        state.lifecycle = LifecycleState::Running;

        // Write `Ready` while holding `state` so no later `Status` or `Exited` frame can
        // overtake `Ready` on the starting client's socket.
        if let Some(entry) = state.clients.get(&start_client_id) {
            let _ = entry.conn.send_frame(&frame);
        }

        Ok(())
    }

    /// Report that cold-boot startup failed before reaching [`WardenStatus::Running`],
    /// replying [`WardenControlMessage::Error`] to the client that sent `StartColdBoot`
    /// (preserving its `correlation_id`) and returning to [`WardenStatus::Idle`].
    pub fn notify_start_failed(
        &self,
        code: i32,
        message: impl Into<String>,
    ) -> Result<(), ControlError> {
        let message = message.into();
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (start_client_id, start_correlation_id) = match state.lifecycle {
            LifecycleState::Starting {
                start_client_id,
                start_correlation_id,
                ..
            } => (start_client_id, start_correlation_id),
            _ => {
                return Err(ControlError::InvalidState {
                    expected: "Starting",
                    actual: state.lifecycle.status(),
                });
            }
        };

        // Encode before mutating state so an invalid error message cannot leave state broken.
        let frame =
            WardenControlMessage::Error { code, message }.encode_frame(start_correlation_id)?;
        state.lifecycle = LifecycleState::Idle;
        state.lease_fence = None;
        state.guest_ready = false;

        if let Some(entry) = state.clients.get(&start_client_id) {
            let _ = entry.conn.send_frame(&frame);
        }

        Ok(())
    }

    /// Record that the guest declared application readiness via `/run/rvisor/ready` and
    /// broadcast [`WardenControlMessage::GuestReady`] (correlation id `0`) to every
    /// connected client that has sent a frame the server decoded and has not received
    /// it yet. A client that sends its first frame later gets it once, after the answer
    /// the handler writes to that frame. A result that is delivered later (`ExecResult`,
    /// `SnapshotCommitted`, `Exited`) may follow `GuestReady`, on any connection.
    ///
    /// Returns [`ControlError::InvalidState`] if called before [`Self::notify_ready`].
    /// Idempotent while running and a no-op once [`Self::notify_exited`] has run.
    pub fn notify_guest_ready(&self) -> Result<(), ControlError> {
        let (frame, targets) = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.lifecycle {
                LifecycleState::Idle | LifecycleState::Starting { .. } => {
                    return Err(ControlError::InvalidState {
                        expected: "Running",
                        actual: state.lifecycle.status(),
                    });
                }
                LifecycleState::Exited { .. } => return Ok(()),
                LifecycleState::Running => {}
            }
            if state.guest_ready {
                return Ok(());
            }

            let frame: Arc<[u8]> = WardenControlMessage::GuestReady.encode_frame(0)?.into();
            state.guest_ready = true;
            if state.shutdown {
                return Ok(());
            }

            let mut targets = Vec::with_capacity(state.clients.len());
            for entry in state.clients.values_mut() {
                if !entry.guest_ready_sent && entry.spoke {
                    entry.guest_ready_sent = true;
                    targets.push(Arc::clone(&entry.conn));
                }
            }
            (frame, targets)
        };

        if targets.is_empty() {
            return Ok(());
        }

        // One writer per client keeps both caller and healthy clients off a stalled peer.
        let mut fallback = Vec::new();
        {
            let mut threads = self
                .shared
                .threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if threads.closed {
                return Ok(());
            }
            for conn in targets {
                let frame = Arc::clone(&frame);
                let writer = Arc::clone(&conn);
                match thread::Builder::new()
                    .name("warden-ctrl-gr".into())
                    .spawn(move || {
                        let _ = writer.send_guest_ready_frame(&frame);
                    }) {
                    Ok(handle) => threads.handles.push(handle),
                    Err(_) => fallback.push(conn),
                }
            }
        }
        for conn in fallback {
            let _ = conn.send_guest_ready_frame(&frame);
        }

        Ok(())
    }

    /// Answer a [`ControlCommand::Snapshot`] on the client connection that asked for it
    /// (a no-op if that client has disconnected).
    pub fn notify_snapshot_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: Result<WardenSnapshotCommitted, (i32, String)>,
    ) -> Result<(), ControlError> {
        let msg = match result {
            Ok(committed) => WardenControlMessage::SnapshotCommitted(committed),
            Err((code, message)) => WardenControlMessage::Error { code, message },
        };
        let frame = msg.encode_frame(correlation_id)?;
        let conn = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.clients.get(&client_id).map(|e| Arc::clone(&e.conn))
        };
        if let Some(conn) = conn {
            let _ = conn.send_frame(&frame);
        }
        Ok(())
    }

    /// Deliver the guest command's result exclusively to its originating connection.
    pub fn notify_exec_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: WardenExecResult,
    ) -> Result<(), ControlError> {
        let conn = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clients
            .get(&client_id)
            .map(|e| Arc::clone(&e.conn));
        if let Some(conn) = conn {
            let frame = WardenControlMessage::ExecResult(result)
                .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, correlation_id)?;
            let _ = conn.send_frame(&frame);
        }
        Ok(())
    }

    /// Record the terminal [`ExitRecord`], transition to [`WardenStatus::Exited`], and
    /// broadcast [`WardenControlMessage::Exited`] to all currently connected clients.
    ///
    /// Calling `notify_exited` after the warden has already exited is an idempotent no-op
    /// that preserves the first recorded [`ExitRecord`].
    pub fn notify_exited(&self, record: ExitRecord) -> Result<(), ControlError> {
        // Validate record encoding before touching shared state.
        let _ = record.encode()?;

        let (frame, targets) = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(state.lifecycle, LifecycleState::Exited { .. }) {
                return Ok(());
            }

            let corr_id = state.last_terminate_corr_id.unwrap_or(0);
            let frame = WardenControlMessage::Exited(record).encode_frame(corr_id)?;
            state.lifecycle = LifecycleState::Exited { record };

            let mut targets = Vec::with_capacity(state.clients.len());
            for entry in state.clients.values_mut() {
                if !entry.exited_sent {
                    entry.exited_sent = true;
                    targets.push(Arc::clone(&entry.conn));
                }
            }
            (frame, targets)
        };

        // Broadcast outside `state` so one stalled client cannot block state queries or peers.
        if targets.len() <= 1 {
            for conn in targets {
                let _ = conn.send_exited_frame(&frame);
            }
        } else {
            let frame = &frame;
            thread::scope(|s| {
                let mut fallback = Vec::new();
                for conn in &targets {
                    if thread::Builder::new()
                        .name("warden-ctrl-exit".into())
                        .spawn_scoped(s, move || {
                            let _ = conn.send_exited_frame(frame);
                        })
                        .is_err()
                    {
                        fallback.push(conn);
                    }
                }
                for conn in fallback {
                    let _ = conn.send_exited_frame(frame);
                }
            });
        }

        Ok(())
    }
}

/// Listening Unix domain socket control server for `rvisor-warden`.
///
/// Binds `--control-socket <path>` cleanly (never connecting out), serves
/// framed [`WardenControlMessage`] requests across worker disconnects and
/// reconnections, delivers runtime commands over a channel, and removes the
/// socket path cleanly on drop.
pub struct WardenControlServer {
    socket_path: PathBuf,
    shared: Arc<Shared>,
    cmd_rx: Mutex<mpsc::Receiver<ControlCommand>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    socket_removed: AtomicBool,
}

/// Wakeup callback invoked when a control command is queued or the server shuts down.
pub type CommandWaker = Arc<dyn Fn() + Send + Sync>;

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
        ControlHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Return the current [`WardenStatus`] (`Idle`, `Running`, or `Exited`).
    pub fn status(&self) -> WardenStatus {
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

    fn command_taken(&self, cmd: ControlCommand) -> ControlCommand {
        if matches!(
            cmd,
            ControlCommand::Exec { .. } | ControlCommand::Snapshot { .. }
        ) {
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

    /// Signal that the sandbox is live and reply [`WardenControlMessage::Ready`].
    pub fn notify_ready(&self) -> Result<(), ControlError> {
        self.handle().notify_ready()
    }

    /// Record guest application readiness and broadcast [`WardenControlMessage::GuestReady`].
    pub fn notify_guest_ready(&self) -> Result<(), ControlError> {
        self.handle().notify_guest_ready()
    }

    /// Signal that cold-boot startup failed before reaching [`WardenStatus::Running`].
    pub fn notify_start_failed(
        &self,
        code: i32,
        message: impl Into<String>,
    ) -> Result<(), ControlError> {
        self.handle().notify_start_failed(code, message)
    }

    /// Record the terminal [`ExitRecord`] and broadcast [`WardenControlMessage::Exited`]
    /// to all currently connected clients.
    pub fn notify_exited(&self, record: ExitRecord) -> Result<(), ControlError> {
        self.handle().notify_exited(record)
    }

    /// Answer a [`ControlCommand::Snapshot`] on the client connection that asked for it.
    pub fn notify_snapshot_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: Result<WardenSnapshotCommitted, (i32, String)>,
    ) -> Result<(), ControlError> {
        self.handle()
            .notify_snapshot_result(client_id, correlation_id, result)
    }

    /// Deliver the guest command's result exclusively to its originating connection.
    pub fn notify_exec_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: WardenExecResult,
    ) -> Result<(), ControlError> {
        self.handle()
            .notify_exec_result(client_id, correlation_id, result)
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

struct BackgroundThreads {
    closed: bool,
    handles: Vec<JoinHandle<()>>,
}

struct Shared {
    config: WardenControlConfig,
    state: Mutex<ServerState>,
    terminate_requested: AtomicBool,
    shutdown_mu: Mutex<bool>,
    shutdown_cvar: Condvar,
    threads: Mutex<BackgroundThreads>,
}

impl Shared {
    fn is_shutdown(&self) -> bool {
        *self.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct ServerState {
    shutdown: bool,
    pending_commands: usize,
    admission_closed: bool,
    lifecycle: LifecycleState,
    guest_ready: bool,
    last_terminate_corr_id: Option<u64>,
    lease_fence: Option<LeaseFence>,
    next_client_id: u64,
    clients: HashMap<u64, ClientEntry>,
    cmd_tx: Option<mpsc::Sender<ControlCommand>>,
    command_waker: Option<CommandWaker>,
}

#[derive(Copy, Clone, Debug)]
enum LifecycleState {
    Idle,
    Starting {
        start_client_id: u64,
        start_correlation_id: u64,
    },
    Running,
    Exited {
        record: ExitRecord,
    },
}

impl LifecycleState {
    const fn status(&self) -> WardenStatus {
        match self {
            Self::Idle | Self::Starting { .. } => WardenStatus::Idle,
            Self::Running => WardenStatus::Running,
            Self::Exited { .. } => WardenStatus::Exited,
        }
    }
}

struct ClientEntry {
    conn: Arc<ClientConn>,
    exited_sent: bool,
    guest_ready_sent: bool,
    spoke: bool,
}

#[derive(Default)]
struct ClientWriteState {
    exited_written: bool,
    write_failed: bool,
}

struct ClientConn {
    stream: UnixStream,
    write_lock: Mutex<ClientWriteState>,
}

impl ClientConn {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            write_lock: Mutex::new(ClientWriteState::default()),
        }
    }

    fn write_locked(&self, guard: &mut ClientWriteState, frame: &[u8]) -> io::Result<()> {
        if guard.write_failed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "control client write stream closed after prior write error",
            ));
        }
        let mut writer = &self.stream;
        if let Err(err) = writer.write_all(frame).and_then(|()| writer.flush()) {
            // A timed-out write may have left a partial frame; forbid any later write on this socket.
            guard.write_failed = true;
            let _ = self.stream.shutdown(Shutdown::Both);
            return Err(err);
        }
        Ok(())
    }

    fn send_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.write_locked(&mut guard, frame)
    }

    fn send_exited_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.exited_written = true;
        self.write_locked(&mut guard, frame)
    }

    fn send_guest_ready_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.exited_written {
            return Ok(());
        }
        self.write_locked(&mut guard, frame)
    }

    fn send_frame_then_exited(&self, primary: &[u8], exited: Option<&[u8]>) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.write_locked(&mut guard, primary)?;
        if let Some(ex) = exited {
            guard.exited_written = true;
            self.write_locked(&mut guard, ex)?;
        }
        Ok(())
    }

    fn send_error(
        &self,
        correlation_id: u64,
        code: i32,
        message: impl Into<String>,
    ) -> io::Result<()> {
        let msg = WardenControlMessage::Error {
            code,
            message: message.into(),
        };
        if let Ok(frame) = msg.encode_frame(correlation_id) {
            self.send_frame(&frame)
        } else {
            Ok(())
        }
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

struct ClientGuard {
    client_id: u64,
    shared: Arc<Shared>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.remove(&self.client_id);
    }
}

fn accept_loop(listener: UnixListener, shared: Arc<Shared>) {
    let mut idle_polls: u32 = 0;

    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                idle_polls = 0;
                reap_finished_threads(&shared);
                handle_accepted_stream(stream, &shared);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if idle_polls.is_multiple_of(16) {
                    reap_finished_threads(&shared);
                }

                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }

                // Poll quickly during initial cold boot or right after activity, then
                // back off to 10ms while quiescent. Wakes immediately on shutdown.
                let wait = if idle_polls < 50 {
                    idle_polls += 1;
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(10)
                };

                let (guard, _) = shared
                    .shutdown_cvar
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cvar
                    .wait_timeout(guard, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }
}

fn reap_finished_threads(shared: &Shared) {
    let finished: Vec<JoinHandle<()>> = {
        let mut threads = shared.threads.lock().unwrap_or_else(|e| e.into_inner());
        let mut done = Vec::new();
        let mut i = 0;
        while i < threads.handles.len() {
            if threads.handles[i].is_finished() {
                done.push(threads.handles.swap_remove(i));
            } else {
                i += 1;
            }
        }
        done
    };

    for handle in finished {
        let _ = handle.join();
    }
}

fn handle_accepted_stream(stream: UnixStream, shared: &Arc<Shared>) {
    // Fail closed on Linux if the connecting peer's effective UID does not match ours.
    if !verify_peer_uid(&stream) {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    // Ensure blocking mode (accepted sockets inherit O_NONBLOCK on some Unix platforms).
    if stream.set_nonblocking(false).is_err() {
        return;
    }

    let read_slice = shared
        .config
        .frame_read_timeout
        .min(MAX_READ_POLL_SLICE)
        .max(Duration::from_millis(1));
    let write_timeout = shared.config.write_timeout.max(Duration::from_millis(1));

    if stream.set_read_timeout(Some(read_slice)).is_err() {
        return;
    }
    if stream.set_write_timeout(Some(write_timeout)).is_err() {
        return;
    }
    if let Some(bytes) = shared.config.send_buffer_size
        && !set_send_buffer_size(&stream, bytes)
    {
        return;
    }

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };

    let (client_id, conn) = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return;
        }
        if state.clients.len() >= shared.config.max_clients {
            drop(state);
            let conn = ClientConn::new(write_stream);
            let _ = conn.send_error(
                0,
                error_codes::TOO_MANY_CLIENTS,
                "too many concurrent control clients",
            );
            conn.shutdown();
            return;
        }

        let client_id = state.next_client_id;
        state.next_client_id += 1;
        let conn = Arc::new(ClientConn::new(write_stream));
        state.clients.insert(
            client_id,
            ClientEntry {
                conn: Arc::clone(&conn),
                exited_sent: false,
                guest_ready_sent: false,
                spoke: false,
            },
        );
        (client_id, conn)
    };

    let thread_shared = Arc::clone(shared);
    let thread_conn = Arc::clone(&conn);
    match thread::Builder::new()
        .name(format!("warden-ctrl-c{client_id}"))
        .spawn(move || connection_loop(client_id, stream, thread_conn, thread_shared))
    {
        Ok(handle) => {
            let mut threads = shared.threads.lock().unwrap_or_else(|e| e.into_inner());
            threads.handles.push(handle);
        }
        Err(_) => {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.clients.remove(&client_id);
        }
    }
}

fn connection_loop(
    client_id: u64,
    mut read_stream: UnixStream,
    conn: Arc<ClientConn>,
    shared: Arc<Shared>,
) {
    let _guard = ClientGuard {
        client_id,
        shared: Arc::clone(&shared),
    };

    loop {
        match read_frame_cancellable(
            &mut read_stream,
            shared.config.max_payload_len,
            shared.config.frame_read_timeout,
            || shared.is_shutdown(),
        ) {
            Ok(None) => break,
            Ok(Some((header, msg))) => {
                if !handle_client_message(client_id, header, msg, &conn, &shared)
                    || !mark_spoke(client_id, &conn, &shared)
                {
                    break;
                }
            }
            Err(FrameError::Io(_)) => break,
            Err(err) => {
                let send_ok = conn
                    .send_error(err.correlation_id(), err.protocol_code(), err.to_string())
                    .is_ok();
                if !send_ok || !err.framing_intact() {
                    break;
                }
            }
        }
    }
}

/// Make a client whose frame was just handled eligible for `GuestReady`, and send it the one
/// it missed if the guest was ready first. Runs after the handler, so an answer the handler
/// writes comes first; a result delivered later does not hold `GuestReady` back.
fn mark_spoke(client_id: u64, conn: &ClientConn, shared: &Shared) -> bool {
    let frame = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let ready = matches!(state.lifecycle, LifecycleState::Running) && state.guest_ready;
        let Some(entry) = state.clients.get_mut(&client_id) else {
            return true;
        };
        entry.spoke = true;
        if !ready || entry.guest_ready_sent {
            return true;
        }
        entry.guest_ready_sent = true;
        WardenControlMessage::GuestReady.encode_frame(0)
    };
    frame.is_ok_and(|frame| conn.send_guest_ready_frame(&frame).is_ok())
}

/// Handle one decoded client message. Returns `true` to keep the connection open,
/// or `false` if writing a reply failed and the connection should close.
fn handle_client_message(
    client_id: u64,
    header: FrameHeader,
    msg: WardenControlMessage,
    conn: &ClientConn,
    shared: &Shared,
) -> bool {
    let corr_id = header.correlation_id;
    match msg {
        WardenControlMessage::QueryStatus => {
            let (status_frame, exited_frame) = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let status = state.lifecycle.status();
                let Ok(status_frame) = WardenControlMessage::Status(status).encode_frame(corr_id)
                else {
                    return false;
                };

                // If the warden already exited, also deliver the recorded ExitRecord once on
                // this connection so a reconnecting worker receives it cleanly without polling.
                let exited_frame = if let LifecycleState::Exited { record } = state.lifecycle
                    && let Some(entry) = state.clients.get_mut(&client_id)
                    && !entry.exited_sent
                {
                    entry.exited_sent = true;
                    WardenControlMessage::Exited(record)
                        .encode_frame(corr_id)
                        .ok()
                } else {
                    None
                };

                (status_frame, exited_frame)
            };

            conn.send_frame_then_exited(&status_frame, exited_frame.as_deref())
                .is_ok()
        }
        WardenControlMessage::StartColdBoot(start) => begin_start(
            client_id,
            corr_id,
            start.lease_deadline_ms,
            ControlCommand::StartColdBoot(start),
            conn,
            shared,
        ),
        WardenControlMessage::StartFromManifest(start) => begin_start(
            client_id,
            corr_id,
            start.lease_deadline_ms,
            ControlCommand::StartFromManifest(start),
            conn,
            shared,
        ),
        WardenControlMessage::Exec(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::Exec {
                request,
                admitted_at: Instant::now(),
                client_id,
                correlation_id: corr_id,
            })
        }
        WardenControlMessage::Snapshot(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id: corr_id,
            })
        }
        WardenControlMessage::Terminate(term) => {
            let (already_exited, waker) = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.lifecycle {
                    LifecycleState::Exited { record } => {
                        if let Some(entry) = state.clients.get_mut(&client_id) {
                            entry.exited_sent = true;
                        }
                        (Some(record), None)
                    }
                    LifecycleState::Idle
                    | LifecycleState::Starting { .. }
                    | LifecycleState::Running => {
                        state.last_terminate_corr_id = Some(corr_id);
                        shared.terminate_requested.store(true, Ordering::Release);
                        let sent = state
                            .cmd_tx
                            .as_ref()
                            .is_some_and(|tx| tx.send(ControlCommand::Terminate(term)).is_ok());
                        let waker = sent.then(|| state.command_waker.clone()).flatten();
                        (None, waker)
                    }
                }
            };
            if let Some(waker) = waker {
                waker();
            }
            match already_exited {
                None => true,
                Some(record) => match WardenControlMessage::Exited(record).encode_frame(corr_id) {
                    Ok(frame) => conn.send_exited_frame(&frame).is_ok(),
                    Err(_) => false,
                },
            }
        }
        WardenControlMessage::Hello {
            min_protocol_version,
            max_protocol_version,
        } => match rvisor_protocol::negotiate_protocol_version(
            min_protocol_version,
            max_protocol_version,
        ) {
            Some(negotiated_protocol_version) => {
                let ack = WardenControlMessage::HelloAck {
                    negotiated_protocol_version,
                };
                let Ok(ack_frame) =
                    ack.encode_frame_with_version(negotiated_protocol_version, corr_id)
                else {
                    return false;
                };
                conn.send_frame(&ack_frame).is_ok()
            }
            None => conn
                .send_error(
                    corr_id,
                    error_codes::UNEXPECTED_MESSAGE,
                    "no mutually supported protocol version",
                )
                .is_ok(),
        },
        WardenControlMessage::RenewLease { lease_deadline_ms } => {
            let reply = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.lifecycle {
                    LifecycleState::Starting { .. } | LifecycleState::Running => {
                        let now = std::time::Instant::now();
                        state.lease_fence = Some(match state.lease_fence {
                            Some(cur) => cur.extend_monotonic_at(now, lease_deadline_ms),
                            None => LeaseFence::from_instant_and_ms(now, lease_deadline_ms),
                        });
                        WardenControlMessage::RenewLeaseAck
                            .encode_frame_with_version(header.version, corr_id)
                            .ok()
                    }
                    LifecycleState::Idle | LifecycleState::Exited { .. } => None,
                }
            };
            match reply {
                Some(frame) => conn.send_frame(&frame).is_ok(),
                None => conn
                    .send_error(
                        corr_id,
                        error_codes::INVALID_STATE,
                        "cannot renew lease when warden is not running",
                    )
                    .is_ok(),
            }
        }
        WardenControlMessage::ConsoleResize { rows, cols } => {
            let waker = {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let sent = matches!(
                    state.lifecycle,
                    LifecycleState::Starting { .. } | LifecycleState::Running
                ) && state.cmd_tx.as_ref().is_some_and(|tx| {
                    tx.send(ControlCommand::ConsoleResize { rows, cols })
                        .is_ok()
                });
                sent.then(|| state.command_waker.clone()).flatten()
            };
            if let Some(waker) = waker {
                waker();
            }
            true
        }
        WardenControlMessage::ExecResult(_)
        | WardenControlMessage::HelloAck { .. }
        | WardenControlMessage::RenewLeaseAck
        | WardenControlMessage::SnapshotCommitted(_)
        | WardenControlMessage::Ready
        | WardenControlMessage::GuestReady
        | WardenControlMessage::Status(_)
        | WardenControlMessage::Exited(_)
        | WardenControlMessage::Error { .. } => conn
            .send_error(
                corr_id,
                error_codes::UNEXPECTED_MESSAGE,
                "unexpected server-only control message from client",
            )
            .is_ok(),
        WardenControlMessage::AgentInfo { .. }
        | WardenControlMessage::Quiesce { .. }
        | WardenControlMessage::Quiesced
        | WardenControlMessage::Lifecycle { .. }
        | WardenControlMessage::LifecycleAck => conn
            .send_error(
                corr_id,
                error_codes::UNEXPECTED_MESSAGE,
                "unsupported guest agent control message",
            )
            .is_ok(),
    }
}

/// Bind `socket_path`, unlinking a stale (unconnected) Unix socket left behind by a
/// crashed process while refusing to disturb an actively listening socket or non-socket file.
fn bind_unix_listener(socket_path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(socket_path) {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            let is_socket = fs::symlink_metadata(socket_path)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false);
            if !is_socket {
                return Err(err);
            }
            match UnixStream::connect(socket_path) {
                Ok(_) => Err(err),
                Err(probe_err) if probe_err.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket_path)?;
                    UnixListener::bind(socket_path)
                }
                Err(_) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Verify via `SO_PEERCRED` on Linux that the connecting peer runs under the same
/// effective UID as this warden process (fail closed).
#[cfg(target_os = "linux")]
fn verify_peer_uid(stream: &UnixStream) -> bool {
    let Ok(peer) = rustix::net::sockopt::socket_peercred(stream) else {
        return false;
    };
    peer.uid == rustix::process::geteuid()
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_uid(_stream: &UnixStream) -> bool {
    true
}

/// Apply `SO_SNDBUF` on Linux for an accepted client stream.
#[cfg(target_os = "linux")]
fn set_send_buffer_size(stream: &UnixStream, bytes: usize) -> bool {
    rustix::net::sockopt::set_socket_send_buffer_size(stream, bytes).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn set_send_buffer_size(_stream: &UnixStream, _bytes: usize) -> bool {
    true
}

fn admit_command(
    shared: &Shared,
    conn: &ClientConn,
    corr_id: u64,
    command: impl FnOnce() -> ControlCommand,
) -> bool {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let (code, message) =
        if state.admission_closed || !matches!(state.lifecycle, LifecycleState::Running) {
            (
                error_codes::INVALID_STATE,
                "command requires a running sandbox with open admission",
            )
        } else if let Some(tx) = &state.cmd_tx {
            if state.pending_commands >= shared.config.max_pending_commands {
                (
                    error_codes::COMMAND_QUEUE_FULL,
                    "runtime command queue is full",
                )
            } else if tx.send(command()).is_ok() {
                state.pending_commands += 1;
                let waker = state.command_waker.clone();
                drop(state);
                if let Some(waker) = waker {
                    waker();
                }
                return true;
            } else {
                (
                    error_codes::INVALID_STATE,
                    "warden runtime command receiver closed",
                )
            }
        } else {
            (
                error_codes::INVALID_STATE,
                "warden control server is shutting down",
            )
        };
    drop(state);
    conn.send_error(corr_id, code, message).is_ok()
}

/// Move an `Idle` warden to `Starting` and hand `command` to the runtime.
fn begin_start(
    client_id: u64,
    corr_id: u64,
    lease_deadline_ms: u64,
    command: ControlCommand,
    conn: &ClientConn,
    shared: &Shared,
) -> bool {
    let (err_msg, waker): (Option<&'static str>, Option<CommandWaker>) = {
        let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut *guard;
        match state.lifecycle {
            LifecycleState::Idle => {
                if let Some(tx) = state.cmd_tx.as_ref() {
                    state.lifecycle = LifecycleState::Starting {
                        start_client_id: client_id,
                        start_correlation_id: corr_id,
                    };
                    state.lease_fence = Some(LeaseFence::from_duration_ms(lease_deadline_ms));

                    if tx.send(command).is_err() {
                        state.lifecycle = LifecycleState::Idle;
                        state.lease_fence = None;
                        (Some("warden runtime command receiver closed"), None)
                    } else {
                        (None, state.command_waker.clone())
                    }
                } else {
                    (Some("warden control server is shutting down"), None)
                }
            }
            LifecycleState::Starting { .. } | LifecycleState::Running => {
                (Some("warden already started"), None)
            }
            LifecycleState::Exited { .. } => (Some("warden already exited"), None),
        }
    };
    if let Some(waker) = waker {
        waker();
    }
    match err_msg {
        None => true,
        Some(msg) => conn
            .send_error(corr_id, error_codes::INVALID_STATE, msg)
            .is_ok(),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn accepted_sndbuf(send_buffer_size: Option<usize>) -> usize {
        let tmp = TempDir::new("rvisor-wc-sndbuf");
        let sock_path = tmp.0.join("warden.sock");
        let cfg = WardenControlConfig {
            send_buffer_size,
            ..WardenControlConfig::default()
        };
        let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();
        let _client = UnixStream::connect(&sock_path).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = server
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.clients.values().next() {
                return rustix::net::sockopt::socket_send_buffer_size(&entry.conn.stream)
                    .expect("read accepted socket SO_SNDBUF");
            }
            drop(state);
            assert!(Instant::now() < deadline, "client was never accepted");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn send_buffer_size_configures_accepted_socket_sndbuf() {
        let small_req = 16 * 1024;
        let large_req = 64 * 1024;

        let small_eff = accepted_sndbuf(Some(small_req));
        let large_eff = accepted_sndbuf(Some(large_req));
        let default_eff = accepted_sndbuf(None);

        let (probe_a, _probe_b) = UnixStream::pair().unwrap();
        let host_default = rustix::net::sockopt::socket_send_buffer_size(&probe_a)
            .expect("read default socket SO_SNDBUF");

        // Linux doubles the requested SO_SNDBUF for kernel bookkeeping overhead.
        assert!(
            small_eff >= small_req && small_eff <= small_req * 2 + 4096,
            "small effective SO_SNDBUF {small_eff} out of expected range for request {small_req}"
        );
        assert!(
            large_eff > small_eff,
            "expected larger request ({large_req} -> {large_eff}) to exceed smaller ({small_req} -> {small_eff})"
        );
        assert_eq!(
            default_eff, host_default,
            "send_buffer_size: None should preserve the host default SO_SNDBUF"
        );
    }
}
