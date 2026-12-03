//! The supervisor alone decides what answers a control request, and waits for neither the
//! guest stream nor a control client: a write blocked on either must not hold up the lease
//! fence or a timed-out exec's successor.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::agent::Client;
use rvisor_protocol::{WardenControlMessage as Msg, WardenExec, WardenExecResult};
use rvisor_warden_control::{ControlHandle, WardenControlServer, write_frame};

use crate::output::{ConsoleOutput, lock_unpoison};

// Allow the guest to kill and reap a timed-out child, drain its pipes (50 ms in the agent)
// and transfer the bounded result over virtio, even when the vCPU is briefly descheduled.
const RESULT_MARGIN: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(super) struct Destination {
    pub client_id: u64,
    pub correlation_id: u64,
}

type Answer = Box<dyn FnOnce(&ControlHandle) + Send>;
type Lanes = (Mutex<HashMap<u64, VecDeque<Answer>>>, Condvar);

/// Answers on their way to control clients. A control write waits up to the server's write
/// timeout on a client that has stopped reading, so a thread for each client with answers
/// pending writes them, in order.
pub(super) struct Answers<'scope, 'env> {
    scope: &'scope thread::Scope<'scope, 'env>,
    control: ControlHandle,
    lanes: Arc<Lanes>,
}

impl<'scope, 'env> Answers<'scope, 'env> {
    pub fn new(scope: &'scope thread::Scope<'scope, 'env>, server: &WardenControlServer) -> Self {
        Self {
            scope,
            control: server.handle(),
            lanes: Arc::default(),
        }
    }

    pub fn send(&self, client_id: u64, answer: impl FnOnce(&ControlHandle) + Send + 'static) {
        let mut lanes = lock_unpoison(&self.lanes.0);
        let writing = lanes.contains_key(&client_id);
        lanes
            .entry(client_id)
            .or_default()
            .push_back(Box::new(answer));
        drop(lanes);
        if writing {
            return;
        }
        let (control, lanes) = (self.control.clone(), self.lanes.clone());
        let spawned = thread::Builder::new()
            .name("vivid-exec-answer".into())
            .spawn_scoped(self.scope, move || write_lane(&control, &lanes, client_id));
        if spawned.is_err() {
            // Without a thread the answer is lost: a control write never runs on the supervisor.
            lock_unpoison(&self.lanes.0).remove(&client_id);
        }
    }

    pub fn exec(&self, dest: Destination, result: WardenExecResult) {
        self.send(dest.client_id, move |control| {
            let _ = control.notify_exec_result(dest.client_id, dest.correlation_id, result);
        });
    }

    pub fn fail(&self, dest: Destination, message: &str) {
        self.exec(
            dest,
            WardenExecResult::Failed {
                code: -5,
                message: message.into(),
            },
        );
    }

    /// Returns once every answer sent so far is written, or after `wait`: a client that does
    /// not read cannot hold what follows for the server's write timeout.
    pub fn flush(&self, wait: Duration) {
        let lanes = lock_unpoison(&self.lanes.0);
        let idle = &self.lanes.1;
        drop(idle.wait_timeout_while(lanes, wait, |lanes| !lanes.is_empty()));
    }
}

fn write_lane(control: &ControlHandle, lanes: &Lanes, client_id: u64) {
    loop {
        let answer = {
            let mut pending = lock_unpoison(&lanes.0);
            let Some(next) = pending.get_mut(&client_id).and_then(VecDeque::pop_front) else {
                pending.remove(&client_id);
                lanes.1.notify_all();
                return;
            };
            next
        };
        answer(control);
    }
}

#[derive(Clone, Copy)]
struct Pending {
    dest: Destination,
    deadline: Instant,
}

impl Pending {
    fn timed_out(self, answers: &Answers<'_, '_>) {
        answers.exec(
            self.dest,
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
                if !console.wait_for_line(b"serving on /dev/hvc1", deadline) {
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
    pub fn poll(&mut self, answers: &Answers<'_, '_>) -> Result<bool, TryRecvError> {
        match self.events.try_recv() {
            Ok(Event::Hello) => return Ok(true),
            Ok(Event::Result(id, result, received)) if id == self.id => {
                if let Some(pending) = self.active
                    && received < pending.deadline
                {
                    self.active = None;
                    answers.exec(pending.dest, result);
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
            pending.timed_out(answers);
        }
        // The caller's clock runs while another exec has the port. Never launch a command
        // that already timed out in the queue.
        self.queue.retain(|(pending, _)| {
            if now < pending.deadline {
                true
            } else {
                pending.timed_out(answers);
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
                answers.fail(pending.dest, "guest agent writer unavailable");
            } else {
                self.active = Some(pending);
            }
        }
        Ok(false)
    }

    pub fn fail_pending(self, answers: &Answers<'_, '_>, reason: &str) {
        if let Some(pending) = self.active {
            answers.fail(pending.dest, reason);
        }
        for (pending, _) in self.queue {
            answers.fail(pending.dest, reason);
        }
    }
}
