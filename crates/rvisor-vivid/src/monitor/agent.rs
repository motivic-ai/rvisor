//! The supervisor alone answers control requests. A blocked write or a partial reply on the
//! guest stream must not hold up the lease fence or prevent a timed-out exec's successor.

use std::collections::VecDeque;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::agent::Client;
use rvisor_protocol::{WardenControlMessage as Msg, WardenExec, WardenExecResult};
use rvisor_warden_control::{WardenControlServer, write_frame};

use crate::output::ConsoleOutput;

// Allow the guest to kill and reap a timed-out child, drain its pipes (50 ms in the agent)
// and transfer the bounded result over virtio, even when the vCPU is briefly descheduled.
const RESULT_MARGIN: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(super) struct Destination {
    pub client_id: u64,
    pub correlation_id: u64,
}

impl Destination {
    fn answer(self, server: &WardenControlServer, result: WardenExecResult) {
        let _ = server
            .handle()
            .notify_exec_result(self.client_id, self.correlation_id, result);
    }

    pub fn fail(self, server: &WardenControlServer, message: &str) {
        self.answer(
            server,
            WardenExecResult::Failed {
                code: -5,
                message: message.into(),
            },
        );
    }
}

#[derive(Clone, Copy)]
struct Pending {
    dest: Destination,
    deadline: Instant,
}

impl Pending {
    fn timed_out(self, server: &WardenControlServer) {
        self.dest.answer(
            server,
            WardenExecResult::Failed {
                code: -110,
                message: "guest agent exec result timed out".into(),
            },
        );
    }
}

enum Event {
    Hello,
    Result(u64, WardenExecResult, Instant),
}

struct Outgoing {
    id: u64,
    deadline: Instant,
    request: WardenExec,
}

pub(super) struct Agent {
    writer: SyncSender<Outgoing>,
    events: Receiver<Event>,
    queue: VecDeque<(Pending, WardenExec)>,
    active: Option<Pending>,
    id: u64,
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
        let (tx, rx) = mpsc::sync_channel::<Outgoing>(1);
        thread::Builder::new()
            .name("vivid-agent-write".into())
            .spawn_scoped(scope, move || {
                for work in rx {
                    if Instant::now() < work.deadline
                        && write_frame(&mut writer, work.id, &Msg::Exec(work.request)).is_err()
                    {
                        let _ = writer.shutdown(Shutdown::Both);
                        break;
                    }
                }
            })?;
        let (events, replies) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("vivid-agent-read".into())
            .spawn_scoped(scope, move || {
                if !console.wait_for(b"serving on /dev/hvc1", deadline) {
                    return;
                }
                let Ok(mut client) = Client::hello(socket, hello_writer) else {
                    return;
                };
                if Instant::now() >= deadline || events.send(Event::Hello).is_err() {
                    return;
                }
                // Keep reading complete frames across host deadlines. Even a late answer split
                // across two virtqueue buffers cannot leave the next exec midway through a frame.
                while let Ok((id, msg)) = client.recv() {
                    let result = match msg {
                        Msg::ExecResult(result) => result,
                        Msg::Error { code, message } => WardenExecResult::Failed { code, message },
                        _ => continue,
                    };
                    if events
                        .send(Event::Result(id, result, Instant::now()))
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            writer: tx,
            events: replies,
            queue: VecDeque::new(),
            active: None,
            id: 1, // Client::hello used id 1.
        })
    }

    pub fn enqueue(&mut self, dest: Destination, request: WardenExec) {
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms) + RESULT_MARGIN;
        self.queue.push_back((Pending { dest, deadline }, request));
    }

    /// True once, for the hello acknowledgement. A closed stream fails outstanding requests.
    pub fn poll(&mut self, server: &WardenControlServer) -> Result<bool, TryRecvError> {
        match self.events.try_recv() {
            Ok(Event::Hello) => return Ok(true),
            Ok(Event::Result(id, result, received)) if id == self.id => {
                if let Some(pending) = self.active
                    && received < pending.deadline
                {
                    self.active = None;
                    pending.dest.answer(server, result);
                }
            }
            Ok(_) | Err(TryRecvError::Empty) => {}
            Err(err) => return Err(err),
        }
        let now = Instant::now();
        if let Some(pending) = self.active
            && now >= pending.deadline
        {
            self.active = None;
            pending.timed_out(server);
        }
        // The caller's clock runs while another exec has the port. Never launch a command
        // that already timed out in the queue.
        self.queue.retain(|(pending, _)| {
            if now < pending.deadline {
                true
            } else {
                pending.timed_out(server);
                false
            }
        });
        if self.active.is_none()
            && let Some((pending, request)) = self.queue.pop_front()
        {
            self.id = self.id.wrapping_add(1).max(1);
            let work = Outgoing {
                id: self.id,
                deadline: pending.deadline,
                request,
            };
            // A writer still blocked after earlier host timeouts can hold only one extra frame.
            // Never wait for space here: the guest may have stopped reading entirely.
            if self.writer.try_send(work).is_err() {
                pending.dest.fail(server, "guest agent writer unavailable");
            } else {
                self.active = Some(pending);
            }
        }
        Ok(false)
    }

    pub fn fail_pending(self, server: &WardenControlServer, reason: &str) {
        if let Some(pending) = self.active {
            pending.dest.fail(server, reason);
        }
        for (pending, _) in self.queue {
            pending.dest.fail(server, reason);
        }
    }
}
