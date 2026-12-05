//! Scoped guest-agent I/O threads bridging [`super::mux::GuestMux`] to the virtio-console
//! agent channel (`rvisor-vivid-agent`).
//!
//! The supervisor alone decides what answers a control request, and waits for neither the
//! guest stream nor a control client: a write blocked on either must not hold up the lease
//! fence, urgent control frames, or healthy clients.

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::vivid_agent::Client;
use rvisor_protocol::{
    LifecycleEvent, PROTOCOL_VERSION, RuntimeControlMessage as Msg, RuntimeExec,
};
use rvisor_warden_control::write_frame;

use crate::output::ConsoleOutput;

use super::answers::{Answers, Destination};
use super::mux::{GuestCommand, GuestMux};
use super::outbound::{OutboundReceiver, OutboundSender, outbound_channel};

const EVENT_CHANNEL_CAPACITY: usize = 64;
const EVENT_POLL_BATCH: usize = 64;
const MAX_QUIESCE_TIMEOUT_MS: u64 = 60_000;

/// Result of one non-blocking [`Agent::poll`] step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PollOutcome {
    /// Guest agent completed its `Hello` (or restored `LifecycleAck`) handshake (returned once).
    Hello,
    /// Pending events were drained without hitting the batch cap.
    Idle,
    /// Hit [`EVENT_POLL_BATCH`]; the supervisor should re-poll immediately without sleeping.
    Busy,
}

enum AgentEvent {
    Hello,
    Frame {
        id: u64,
        msg: Msg,
        received: Instant,
    },
}

fn spawn_writer<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    mut writer: UnixStream,
) -> io::Result<OutboundSender> {
    let (outbound_tx, outbound_rx): (OutboundSender, OutboundReceiver) = outbound_channel();
    thread::Builder::new()
        .name("vivid-agent-write".into())
        .spawn_scoped(scope, move || {
            while let Some(frame) = outbound_rx.recv() {
                if frame.deadline.is_some_and(|d| Instant::now() >= d) {
                    continue;
                }
                if write_frame(&mut writer, frame.id, &frame.msg).is_err() {
                    outbound_rx.close();
                    let _ = writer.shutdown(Shutdown::Both);
                    break;
                }
            }
        })?;
    Ok(outbound_tx)
}

fn read_loop(mut client: Client<UnixStream, UnixStream>, events: SyncSender<AgentEvent>) {
    // Keep reading complete frames across host deadlines. Even a late answer split
    // across two virtqueue buffers cannot leave the next frame midway through.
    while let Ok((id, msg)) = client.recv() {
        if events
            .send(AgentEvent::Frame {
                id,
                msg,
                received: Instant::now(),
            })
            .is_err()
        {
            break;
        }
    }
}

pub(super) struct Agent {
    events: Receiver<AgentEvent>,
    mux: GuestMux,
}

impl Agent {
    pub fn start<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        socket: UnixStream,
        console: ConsoleOutput,
        deadline: Instant,
    ) -> io::Result<Self> {
        let writer = socket.try_clone()?;
        let hello_writer = socket.try_clone()?;
        let outbound_tx = spawn_writer(scope, writer)?;

        let (events, replies) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        thread::Builder::new()
            .name("vivid-agent-read".into())
            .spawn_scoped(scope, move || {
                if !console.wait_for_line(b"serving on /dev/hvc1", deadline) {
                    return;
                }
                let Ok(client) = Client::hello(socket, hello_writer) else {
                    return;
                };
                if Instant::now() >= deadline || events.send(AgentEvent::Hello).is_err() {
                    return;
                }
                read_loop(client, events);
            })?;

        Ok(Self {
            events: replies,
            mux: GuestMux::new(outbound_tx),
        })
    }

    /// Attaches to an already-running guest agent inside a restored or cloned machine.
    ///
    /// Does not wait for the boot banner or send `Hello`; instead immediately delivers
    /// `Msg::Lifecycle` and emits [`PollOutcome::Hello`] once `Msg::LifecycleAck` arrives.
    pub fn start_restored<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        socket: UnixStream,
        event: LifecycleEvent,
        operation_id: u64,
        wall_time_unix_ns: u64,
        deadline: Instant,
    ) -> io::Result<Self> {
        let writer = socket.try_clone()?;
        let lifecycle_writer = socket.try_clone()?;
        let outbound_tx = spawn_writer(scope, writer)?;

        let (events, replies) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        thread::Builder::new()
            .name("vivid-agent-read".into())
            .spawn_scoped(scope, move || {
                let mut client =
                    Client::attach(socket, lifecycle_writer, PROTOCOL_VERSION, operation_id);
                if client
                    .notify(event, operation_id, wall_time_unix_ns)
                    .is_err()
                {
                    return;
                }
                if Instant::now() >= deadline || events.send(AgentEvent::Hello).is_err() {
                    return;
                }
                read_loop(client, events);
            })?;

        Ok(Self {
            events: replies,
            mux: GuestMux::with_initial_id(outbound_tx, operation_id.wrapping_add(1)),
        })
    }

    /// Sends `Msg::Quiesce` on the high-priority lane and waits for `Msg::Quiesced`.
    pub fn quiesce(
        &mut self,
        operation_id: u64,
        timeout: Duration,
        answers: &Answers<'_, '_>,
    ) -> Result<(), String> {
        if self.mux.has_active_exec() {
            return Err(String::from(
                "cannot quiesce guest agent while an exec is running",
            ));
        }
        let deadline = super::bounded_deadline(Instant::now(), timeout);
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(MAX_QUIESCE_TIMEOUT_MS)
            .clamp(1, MAX_QUIESCE_TIMEOUT_MS);
        let id = self
            .mux
            .send_control_frame(
                deadline,
                Msg::Quiesce {
                    operation_id,
                    timeout_ms,
                },
            )
            .map_err(|_| String::from("guest agent writer unavailable"))?;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(String::from("guest agent quiesce timed out"));
            }
            match self.events.recv_timeout(deadline - now) {
                Ok(AgentEvent::Frame {
                    id: got,
                    msg: Msg::Quiesced,
                    ..
                }) if got == id => return Ok(()),
                Ok(AgentEvent::Frame {
                    id: got,
                    msg: Msg::Error { code, message },
                    ..
                }) if got == id => {
                    return Err(format!("guest agent refused quiesce ({code}): {message}"));
                }
                Ok(AgentEvent::Frame {
                    id: other_id,
                    msg,
                    received,
                }) => {
                    self.mux
                        .handle_agent_frame(other_id, msg, received, answers);
                }
                Ok(AgentEvent::Hello) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return Err(String::from("guest agent quiesce timed out"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(String::from("guest agent disconnected during quiesce"));
                }
            }
        }
    }

    /// Sends `Msg::Lifecycle` on the high-priority lane and waits for `Msg::LifecycleAck`.
    pub fn lifecycle(
        &mut self,
        event: LifecycleEvent,
        operation_id: u64,
        wall_time_unix_ns: u64,
        timeout: Duration,
        answers: &Answers<'_, '_>,
    ) -> Result<(), String> {
        let deadline = super::bounded_deadline(Instant::now(), timeout);
        let id = self
            .mux
            .send_control_frame(
                deadline,
                Msg::Lifecycle {
                    event,
                    operation_id,
                    wall_time_unix_ns,
                },
            )
            .map_err(|_| String::from("guest agent writer unavailable"))?;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(String::from(
                    "guest agent lifecycle acknowledgement timed out",
                ));
            }
            match self.events.recv_timeout(deadline - now) {
                Ok(AgentEvent::Frame {
                    id: got,
                    msg: Msg::LifecycleAck,
                    ..
                }) if got == id => return Ok(()),
                Ok(AgentEvent::Frame {
                    id: got,
                    msg: Msg::Error { code, message },
                    ..
                }) if got == id => {
                    return Err(format!(
                        "guest agent refused lifecycle event ({code}): {message}"
                    ));
                }
                Ok(AgentEvent::Frame {
                    id: other_id,
                    msg,
                    received,
                }) => {
                    self.mux
                        .handle_agent_frame(other_id, msg, received, answers);
                }
                Ok(AgentEvent::Hello) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return Err(String::from(
                        "guest agent lifecycle acknowledgement timed out",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(String::from(
                        "guest agent disconnected during lifecycle notification",
                    ));
                }
            }
        }
    }

    pub fn enqueue_exec(&mut self, dest: Destination, request: RuntimeExec, admitted_at: Instant) {
        self.mux.enqueue_exec(dest, request, admitted_at);
    }

    pub fn forward(&mut self, dest: Destination, cmd: GuestCommand, answers: &Answers<'_, '_>) {
        self.mux.forward(dest, cmd, answers);
    }

    /// Drain guest replies, client disconnect notices, and legacy `Exec` deadlines.
    ///
    /// Returns [`PollOutcome::Hello`] once on handshake completion, [`PollOutcome::Busy`] when
    /// a full event batch was processed, [`PollOutcome::Idle`] otherwise, or
    /// `Err(TryRecvError::Disconnected)` once the guest agent channel closes.
    pub fn poll(&mut self, answers: &Answers<'_, '_>) -> Result<PollOutcome, TryRecvError> {
        while let Some(client_id) = answers.try_recv_disconnected() {
            self.mux.on_client_disconnected(client_id);
        }

        let mut processed = 0usize;
        while processed < EVENT_POLL_BATCH {
            match self.events.try_recv() {
                Ok(AgentEvent::Hello) => return Ok(PollOutcome::Hello),
                Ok(AgentEvent::Frame { id, msg, received }) => {
                    self.mux.handle_agent_frame(id, msg, received, answers);
                    processed += 1;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(TryRecvError::Disconnected),
            }
        }

        self.mux.tick_execs(Instant::now(), answers);
        Ok(if processed == EVENT_POLL_BATCH {
            PollOutcome::Busy
        } else {
            PollOutcome::Idle
        })
    }

    pub fn fail_pending(self, answers: &Answers<'_, '_>, reason: &str) {
        self.mux.fail_all(answers, reason);
    }

    /// Blocks up to `timeout` waiting for the initial `AgentEvent::Hello` (`HelloAck` on cold
    /// boot or `LifecycleAck` after `start_restored`), forwarding any unrelated frames through
    /// `answers` without losing them.
    pub fn wait_for_hello(
        &mut self,
        timeout: Duration,
        answers: &Answers<'_, '_>,
    ) -> Result<(), String> {
        let deadline = super::bounded_deadline(Instant::now(), timeout);
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(String::from("guest agent rollback lifecycle timed out"));
            }
            match self.events.recv_timeout(deadline - now) {
                Ok(AgentEvent::Hello) => return Ok(()),
                Ok(AgentEvent::Frame { id, msg, received }) => {
                    self.mux.handle_agent_frame(id, msg, received, answers);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(String::from("guest agent rollback lifecycle timed out"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(String::from("guest agent disconnected during rollback"));
                }
            }
        }
    }
}
