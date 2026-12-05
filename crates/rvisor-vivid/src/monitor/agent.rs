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

use rvisor_protocol::vivid_agent::Client;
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

    pub fn refuse_exec(&self, dest: Destination) {
        self.send(dest.client_id, move |control| {
            super::refuse_exec(control, dest.client_id, dest.correlation_id)
        });
    }

    pub fn refuse_snapshot(&self, dest: Destination) {
        self.send(dest.client_id, move |control| {
            super::refuse_snapshot(control, dest.client_id, dest.correlation_id)
        });
    }

    pub fn refuse_unsupported(&self, dest: Destination, message: &'static str) {
        self.send(dest.client_id, move |control| {
            super::refuse_unsupported(control, dest.client_id, dest.correlation_id, message)
        });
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

    pub fn enqueue(&mut self, dest: Destination, request: WardenExec, admitted_at: Instant) {
        let span = Duration::from_millis(request.timeout_ms).saturating_add(RESULT_MARGIN);
        let deadline = super::bounded_deadline(admitted_at, span);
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame};

    use super::super::tests::test_dir;
    use super::*;

    const LIVENESS: Duration = Duration::from_secs(30);

    #[test]
    fn a_write_that_cannot_finish_holds_up_only_its_own_clients_later_answers() {
        let dir = test_dir("answers");
        let server = WardenControlServer::bind(dir.path().join("control.sock")).unwrap();
        thread::scope(|scope| {
            let answers = Answers::new(scope, &server);
            let queued = |client: u64| {
                lock_unpoison(&answers.lanes.0)
                    .get(&client)
                    .map(VecDeque::len)
            };
            let (wrote, written) = mpsc::channel();
            let (entered, in_write) = mpsc::channel();
            // Dropped when this closure unwinds, so a failed assertion below still lets the
            // scope join the writer.
            let (release, held) = mpsc::channel::<()>();
            let stalled = wrote.clone();
            answers.send(1, move |_| {
                entered.send(()).unwrap();
                let _ = held.recv_timeout(LIVENESS);
                let _ = stalled.send("stalled");
            });
            in_write.recv_timeout(LIVENESS).unwrap();

            // Client 1's writer is in a write and stays there. What the supervisor owes that
            // client meanwhile is queued behind it, and the supervisor is not held.
            let dest = Destination {
                client_id: 1,
                correlation_id: 7,
            };
            answers.refuse_snapshot(dest);
            answers.refuse_exec(dest);
            answers.fail(dest, "machine ended");
            for later in ["second", "third"] {
                let wrote = wrote.clone();
                answers.send(1, move |_| {
                    let _ = wrote.send(later);
                });
            }
            assert_eq!(queued(1), Some(5));

            let other = wrote.clone();
            answers.send(2, move |_| {
                let _ = other.send("another client");
            });
            assert_eq!(written.recv_timeout(LIVENESS), Ok("another client"));

            // The wait for answers ends at its bound, not when this client's are written.
            answers.flush(Duration::from_millis(20));
            assert_eq!(queued(1), Some(5));

            release.send(()).unwrap();
            for answer in ["stalled", "second", "third"] {
                assert_eq!(written.recv_timeout(LIVENESS), Ok(answer));
            }
            answers.flush(LIVENESS);
            assert_eq!(queued(1), None);

            answers.send(1, move |_| {
                let _ = wrote.send("after the lane emptied");
            });
            assert_eq!(written.recv_timeout(LIVENESS), Ok("after the lane emptied"));
        });
        server.shutdown();
    }

    #[test]
    fn an_exec_expired_before_enqueue_times_out_without_writing_to_the_agent() {
        let dir = test_dir("expired-at-admission");
        let socket = dir.path().join("control.sock");
        let server = WardenControlServer::bind(&socket).unwrap();
        let mut client = UnixStream::connect(&socket).unwrap();
        client.set_read_timeout(Some(LIVENESS)).unwrap();
        write_frame(&mut client, 1, &Msg::QueryStatus).unwrap();
        assert!(matches!(
            read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
            Some((_, Msg::Status(_)))
        ));

        let (writer, outgoing) = mpsc::sync_channel(1);
        let (_events_tx, events) = mpsc::sync_channel(1);
        let mut agent = Agent {
            writer,
            events,
            queue: VecDeque::new(),
            active: None,
            id: 1,
        };
        let expired = Instant::now() - (RESULT_MARGIN + Duration::from_millis(200));
        agent.enqueue(
            Destination {
                client_id: 1,
                correlation_id: 7,
            },
            WardenExec {
                argv: vec!["/bin/true".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 100,
            },
            expired,
        );

        thread::scope(|scope| {
            let answers = Answers::new(scope, &server);
            assert_eq!(agent.poll(&answers), Ok(false));
            answers.flush(LIVENESS);
        });

        assert!(agent.active.is_none());
        assert!(agent.queue.is_empty());
        assert!(matches!(outgoing.try_recv(), Err(TryRecvError::Empty)));
        let (hdr, msg) = read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .unwrap()
            .unwrap();
        assert_eq!(hdr.correlation_id, 7);
        assert_eq!(
            msg,
            Msg::ExecResult(WardenExecResult::Failed {
                code: -110,
                message: "guest agent exec result timed out".into(),
            })
        );
        server.shutdown();
    }
}
