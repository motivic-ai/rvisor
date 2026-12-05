//! Internal shared server state and per-client connection framing.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use rvisor_protocol::{ExitRecord, RuntimeControlMessage, RuntimeStatus};

use crate::lease::LeaseFence;

use super::rollback::PendingRollback;
use super::wave4::Wave4FsDiffCommand;
use super::{CommandWaker, ControlCommand, WardenControlConfig};

pub(super) struct BackgroundThreads {
    pub(super) closed: bool,
    pub(super) handles: Vec<JoinHandle<()>>,
}

pub(super) struct Shared {
    pub(super) config: WardenControlConfig,
    pub(super) state: Mutex<ServerState>,
    pub(super) terminate_requested: AtomicBool,
    pub(super) shutdown_mu: Mutex<bool>,
    pub(super) shutdown_cvar: Condvar,
    pub(super) threads: Mutex<BackgroundThreads>,
}

impl Shared {
    pub(super) fn is_shutdown(&self) -> bool {
        *self.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) struct ServerState {
    pub(super) shutdown: bool,
    pub(super) pending_commands: usize,
    pub(super) admission_closed: bool,
    pub(super) lifecycle: LifecycleState,
    pub(super) guest_ready: bool,
    pub(super) last_terminate_corr_id: Option<u64>,
    pub(super) lease_fence: Option<LeaseFence>,
    pub(super) next_client_id: u64,
    pub(super) clients: HashMap<u64, ClientEntry>,
    pub(super) cmd_tx: Option<mpsc::Sender<ControlCommand>>,
    pub(super) wave4_fs_diff_tx: Option<mpsc::Sender<Wave4FsDiffCommand>>,
    pub(super) rollback_tx: Option<mpsc::Sender<PendingRollback>>,
    pub(super) command_waker: Option<CommandWaker>,
}

#[derive(Copy, Clone, Debug)]
pub(super) enum LifecycleState {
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
    pub(super) const fn status(&self) -> RuntimeStatus {
        match self {
            Self::Idle | Self::Starting { .. } => RuntimeStatus::Idle,
            Self::Running => RuntimeStatus::Running,
            Self::Exited { .. } => RuntimeStatus::Exited,
        }
    }
}

pub(super) struct ClientEntry {
    pub(super) conn: Arc<ClientConn>,
    pub(super) exited_sent: bool,
    pub(super) guest_ready_sent: bool,
    pub(super) spoke: bool,
}

#[derive(Default)]
struct ClientWriteState {
    exited_written: bool,
    write_failed: bool,
}

pub(super) struct ClientConn {
    pub(super) stream: UnixStream,
    write_lock: Mutex<ClientWriteState>,
}

impl ClientConn {
    pub(super) fn new(stream: UnixStream) -> Self {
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

    pub(super) fn send_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.write_locked(&mut guard, frame)
    }

    pub(super) fn send_exited_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.exited_written = true;
        self.write_locked(&mut guard, frame)
    }

    pub(super) fn send_guest_ready_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.exited_written {
            return Ok(());
        }
        self.write_locked(&mut guard, frame)
    }

    pub(super) fn send_frame_then_exited(
        &self,
        primary: &[u8],
        exited: Option<&[u8]>,
    ) -> io::Result<()> {
        let mut guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.write_locked(&mut guard, primary)?;
        if let Some(ex) = exited {
            guard.exited_written = true;
            self.write_locked(&mut guard, ex)?;
        }
        Ok(())
    }

    pub(super) fn send_error(
        &self,
        correlation_id: u64,
        code: i32,
        message: impl Into<String>,
    ) -> io::Result<()> {
        let msg = RuntimeControlMessage::Error {
            code,
            message: message.into(),
        };
        if let Ok(frame) = msg.encode_frame(correlation_id) {
            self.send_frame(&frame)
        } else {
            Ok(())
        }
    }

    pub(super) fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub(super) struct ClientGuard {
    pub(super) client_id: u64,
    pub(super) shared: Arc<Shared>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.remove(&self.client_id);
    }
}
