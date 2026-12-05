//! Scoped guest-agent I/O threads bridging [`super::mux::GuestMux`] to the virtio-console
//! agent channel (`rvisor-vivid-agent`).
//!
//! The supervisor alone decides what answers a control request, and waits for neither the
//! guest stream nor a control client: a write blocked on either must not hold up the lease
//! fence, urgent control frames, or healthy clients.

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Instant;

use rvisor_protocol::vivid_agent::Client;
use rvisor_protocol::{WardenControlMessage as Msg, WardenExec};
use rvisor_warden_control::write_frame;

use crate::output::ConsoleOutput;

use super::answers::{Answers, Destination};
use super::mux::{GuestCommand, GuestMux};
use super::outbound::outbound_channel;

const EVENT_CHANNEL_CAPACITY: usize = 64;
const EVENT_POLL_BATCH: usize = 64;

/// Result of one non-blocking [`Agent::poll`] step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PollOutcome {
    /// Guest agent completed its `Hello` handshake (returned once).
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
        let mut writer = socket.try_clone()?;
        let hello_writer = socket.try_clone()?;
        let (outbound_tx, outbound_rx) = outbound_channel();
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

        let (events, replies) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        thread::Builder::new()
            .name("vivid-agent-read".into())
            .spawn_scoped(scope, move || {
                if !console.wait_for_line(b"serving on /dev/hvc1", deadline) {
                    return;
                }
                let Ok(mut client) = Client::hello(socket, hello_writer) else {
                    return;
                };
                if Instant::now() >= deadline || events.send(AgentEvent::Hello).is_err() {
                    return;
                }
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
            })?;

        Ok(Self {
            events: replies,
            mux: GuestMux::new(outbound_tx),
        })
    }

    pub fn enqueue_exec(&mut self, dest: Destination, request: WardenExec, admitted_at: Instant) {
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
}
