#![forbid(unsafe_code)]

//! The host's `Client` against the agent it is written for, over a socket pair, and against
//! scripted peers. The guest is a stand-in: no test flushes this host or sets its clock.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::agent::{
    AgentConfig, AgentError, AgentInfo, CONTROL_ERR_INVALID_STATE, Client, ClientError, Guest,
    serve_on,
};
use rvisor_guest::{BINARY_VERSION_TAG, Events};
use rvisor_protocol::{
    FrameHeader, LifecycleEvent, PROTOCOL_VERSION, WardenControlMessage as Msg, WardenExec,
    WardenExecResult,
};

const WAIT: Duration = Duration::from_secs(20);
const WALL: u64 = 1_800_000_000_123_456_789;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-agent-client-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A guest that records what the agent did to it. `hold_flush` makes the next flush wait
/// until the returned sender is used or dropped.
#[derive(Default)]
struct FakeGuest {
    flushes: AtomicUsize,
    clock: Mutex<Vec<u64>>,
    clock_fails: AtomicBool,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl FakeGuest {
    fn hold_flush(&self) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel();
        *self.gate.lock().unwrap() = Some(gate);
        release
    }
}

impl Guest for FakeGuest {
    fn flush(&self) {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.recv();
        }
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }

    fn set_wall_clock(&self, unix_ns: u64) -> io::Result<()> {
        if self.clock_fails.load(Ordering::SeqCst) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.clock.lock().unwrap().push(unix_ns);
        Ok(())
    }
}

/// An agent serving one end of a socket pair, and the other end with read and write timeouts.
struct Session {
    guest: Arc<FakeGuest>,
    events: PathBuf,
    host: Option<UnixStream>,
    served: Option<thread::JoinHandle<Result<(), AgentError>>>,
    tmp: TempDir,
}

impl Session {
    fn start(label: &str, guest: FakeGuest) -> Self {
        let tmp = TempDir::new(label);
        let events = tmp.0.join("run").join("events");
        let (agent, host) = UnixStream::pair().expect("socket pair");
        for timeout in [UnixStream::set_read_timeout, UnixStream::set_write_timeout] {
            timeout(&host, Some(WAIT)).expect("set timeout");
        }
        let guest = Arc::new(guest);
        let config = AgentConfig {
            events_path: Some(events.clone()),
            ..AgentConfig::default()
        };
        let served = {
            let guest = Arc::clone(&guest);
            thread::spawn(move || {
                let writer = agent.try_clone().expect("clone agent stream");
                serve_on(agent, writer, config, &*guest)
            })
        };
        Self {
            guest,
            events,
            host: Some(host),
            served: Some(served),
            tmp,
        }
    }

    fn stream(&self) -> UnixStream {
        let host = self.host.as_ref().expect("host end open");
        host.try_clone().expect("clone host stream")
    }

    fn hello(&self) -> Client<UnixStream, UnixStream> {
        Client::hello(self.stream(), self.stream()).expect("hello")
    }

    /// Have the guest append a byte to a file. False when the agent refuses because the guest
    /// is quiesced, and then the file has not grown.
    fn writes(&self, client: &mut Client<UnixStream, UnixStream>) -> bool {
        let file = self.tmp.0.join("written");
        let len = || fs::read(&file).map_or(0, |bytes| bytes.len());
        let before = len();
        let ran = match client.exec(sh(&format!("printf w >> '{}'", file.display()))) {
            Ok(result) => {
                assert_eq!(result, said(""));
                true
            }
            Err(ClientError::Refused {
                code: CONTROL_ERR_INVALID_STATE,
                message,
            }) if message.contains("quiesced") => false,
            Err(other) => panic!("the write neither ran nor was refused as quiesced: {other:?}"),
        };
        assert_eq!(len() - before, usize::from(ran));
        ran
    }

    fn events(&self) -> Events {
        let text = fs::read_to_string(&self.events).expect("events file");
        Events::parse(&text, &self.events).expect("events parse")
    }

    /// Close the host's end and return how the agent's session ended.
    fn finish(mut self) -> Result<(), AgentError> {
        let host = self.host.take().expect("host end open");
        host.shutdown(std::net::Shutdown::Both).expect("shutdown");
        self.served.take().unwrap().join().expect("agent thread")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown(std::net::Shutdown::Both);
        }
        if let Some(served) = self.served.take() {
            let _ = served.join();
        }
    }
}

fn sh(script: &str) -> WardenExec {
    WardenExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: 30_000,
    }
}

fn said(text: &str) -> WardenExecResult {
    WardenExecResult::Exited {
        exit_code: 0,
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

fn refusal(result: Result<(), ClientError>) -> String {
    match result {
        Err(ClientError::Refused {
            code: CONTROL_ERR_INVALID_STATE,
            message,
        }) => message,
        other => panic!("expected a refusal for the agent's state, got {other:?}"),
    }
}

fn flushes(session: &Session) -> usize {
    session.guest.flushes.load(Ordering::SeqCst)
}

fn clock(session: &Session) -> Vec<u64> {
    session.guest.clock.lock().unwrap().clone()
}

const SOON: Duration = Duration::from_secs(5);

#[test]
fn hello_returns_on_its_acknowledgement_and_exec_runs_in_the_guest() {
    let session = Session::start("hello", FakeGuest::default());
    let mut client = session.hello();
    assert_eq!(client.exec(sh("printf one")).unwrap(), said("one"));
    // The agent's introduction was on the stream before that answer.
    assert_eq!(
        client.agent_info(),
        Some(&AgentInfo {
            agent_version: BINARY_VERSION_TAG.to_owned(),
            guest_os: "linux".to_owned(),
            guest_arch: std::env::consts::ARCH.to_owned(),
        })
    );
    assert_eq!(client.exec(sh("printf two")).unwrap(), said("two"));
    drop(client);
    assert!(session.finish().is_ok());
}

#[test]
fn quiesce_flushes_and_then_only_its_repeat_or_a_lifecycle_event_is_answered_as_asked() {
    let session = Session::start("quiesce", FakeGuest::default());
    let mut client = session.hello();

    client.quiesce(7, SOON).unwrap();
    assert_eq!(flushes(&session), 1);

    // Quiesced: a command, a quiesce for another operation and a hello are refused.
    assert!(!session.writes(&mut client));
    assert!(refusal(client.quiesce(8, SOON)).contains("quiesced"));
    let hello = Msg::Hello {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    let id = client.send(&hello).unwrap();
    assert!(matches!(
        client.recv().unwrap(),
        (got, Msg::Error { code: CONTROL_ERR_INVALID_STATE, .. }) if got == id
    ));

    // The same request again is acknowledged again, and the guest is not flushed twice.
    client.quiesce(7, SOON).unwrap();
    assert_eq!(flushes(&session), 1);
    assert!(!session.writes(&mut client));

    // The refused operation never held the guest: releasing it releases nothing.
    client.release(8).unwrap();
    assert!(!session.writes(&mut client));
    client.release(7).unwrap();
    assert!(session.writes(&mut client));
    assert!(!session.events.exists());
}

/// What the review of the contract asked to see: a guest that was quiesced and not restored
/// takes a write again with its programs told nothing, and a restore and a clone are each told.
#[test]
fn a_guest_that_runs_on_is_released_untold_and_a_restore_or_a_clone_is_announced() {
    let session = Session::start("release", FakeGuest::default());
    let mut client = session.hello();
    assert!(session.writes(&mut client));
    let quiesce = |operation_id| Msg::Quiesce {
        operation_id,
        timeout_ms: 5_000,
    };
    let untold = || {
        assert!(!session.events.exists());
        assert!(clock(&session).is_empty());
    };

    // The guest goes quiet and the host never reads the acknowledgement. It releases the
    // operation without knowing whether the quiesce took.
    client.send(&quiesce(1)).unwrap();
    client.release(1).unwrap();
    assert_eq!(flushes(&session), 1);
    assert!(session.writes(&mut client));
    untold();

    // Or it asks again, and the guest is quiesced once.
    client.send(&quiesce(2)).unwrap();
    client.quiesce(2, SOON).unwrap();
    assert_eq!(flushes(&session), 2);
    assert!(!session.writes(&mut client));
    client.release(2).unwrap();
    assert!(session.writes(&mut client));
    untold();

    // A fork of a running parent: quiesced, captured, and the parent runs on.
    client.quiesce(3, SOON).unwrap();
    client.release(3).unwrap();
    assert!(session.writes(&mut client));
    untold();

    // A restore as the same job and a restore as a clone are different news, each with the
    // host's clock.
    client.quiesce(4, SOON).unwrap();
    client.notify(LifecycleEvent::Resumed, 5, WALL).unwrap();
    assert!(session.writes(&mut client));
    assert_eq!(
        fs::read_to_string(&session.events).unwrap(),
        "cloned 0\nresumed 1\n"
    );
    client.quiesce(6, SOON).unwrap();
    client.notify(LifecycleEvent::Cloned, 7, WALL + 1).unwrap();
    assert!(session.writes(&mut client));
    let events = session.events();
    assert_eq!((events.cloned(), events.resumed()), (1, 1));
    assert_eq!(clock(&session), [WALL, WALL + 1]);

    // A restore needs no quiesce this agent remembers before it.
    client.notify(LifecycleEvent::Resumed, 8, WALL + 2).unwrap();
    assert_eq!(session.events().resumed(), 2);
    assert_eq!(flushes(&session), 5);
}

#[test]
fn a_release_that_is_late_or_names_another_operation_leaves_the_quiesce_alone() {
    let session = Session::start("late", FakeGuest::default());
    let mut client = session.hello();

    // Nothing is quiesced: acknowledged, and nothing to do.
    client.release(1).unwrap();
    assert!(session.writes(&mut client));

    client.quiesce(1, SOON).unwrap();
    client.release(1).unwrap();
    client.quiesce(2, SOON).unwrap();
    // The first release again, as a host that lost its answer sends it, and a release of an
    // operation that never was.
    for other in [1, 3] {
        client.release(other).unwrap();
        assert!(!session.writes(&mut client), "released by {other}");
    }
    client.release(2).unwrap();
    assert!(session.writes(&mut client));
    assert!(!session.events.exists());
    assert!(clock(&session).is_empty());
}

#[test]
fn a_restore_announced_twice_is_told_once_and_does_not_end_a_later_quiesce() {
    let session = Session::start("repeat", FakeGuest::default());
    let mut client = session.hello();

    client.notify(LifecycleEvent::Resumed, 5, WALL).unwrap();
    client.notify(LifecycleEvent::Resumed, 5, WALL + 9).unwrap();
    assert_eq!(
        fs::read_to_string(&session.events).unwrap(),
        "cloned 0\nresumed 1\n"
    );
    assert_eq!(clock(&session), [WALL]);

    client.quiesce(6, SOON).unwrap();
    client.notify(LifecycleEvent::Resumed, 5, WALL + 9).unwrap();
    assert!(!session.writes(&mut client));

    // Another restore is another event, and ends the quiesce the machine was saved in.
    client
        .notify(LifecycleEvent::Resumed, 7, WALL + 10)
        .unwrap();
    assert!(session.writes(&mut client));
    assert_eq!(session.events().resumed(), 2);
    assert_eq!(clock(&session), [WALL, WALL + 10]);
}

#[test]
fn quiesce_is_refused_while_a_command_runs() {
    let session = Session::start("busy", FakeGuest::default());
    let mut client = session.hello();

    // The agent kills it when the session ends.
    client.send(&Msg::Exec(sh("sleep 300"))).unwrap();
    assert!(refusal(client.quiesce(1, SOON)).contains("an exec is running"));
    assert_eq!(flushes(&session), 0);

    // Not quiesced: the session serves on beside the running command.
    assert!(session.writes(&mut client));
}

#[test]
fn quiesce_whose_flush_overruns_is_refused_and_the_agent_is_not_quiesced() {
    let session = Session::start("overrun", FakeGuest::default());
    let mut client = session.hello();

    let release = session.guest.hold_flush();
    let why = refusal(client.quiesce(1, Duration::from_millis(50)));
    assert!(why.contains("did not finish in 50 ms"), "{why}");
    assert!(session.writes(&mut client));

    // The flush that overran returns in its own time, on its own thread.
    drop(release);
    let since = Instant::now();
    while flushes(&session) == 0 {
        assert!(since.elapsed() < WAIT, "the held flush never returned");
        thread::yield_now();
    }
    client.quiesce(2, SOON).unwrap();
    assert_eq!(flushes(&session), 2);
    client.release(2).unwrap();

    // What the protocol does not carry never reaches the agent: a timeout out of range, and
    // operation zero.
    let unsent = [
        client.quiesce(3, Duration::ZERO),
        client.quiesce(3, Duration::from_secs(301)),
        client.quiesce(0, SOON),
        client.release(0),
        client.notify(LifecycleEvent::Cloned, 0, WALL),
    ];
    for result in unsent {
        assert!(
            matches!(result, Err(ClientError::Protocol(_))),
            "{result:?}"
        );
    }
    assert!(session.writes(&mut client));
    assert_eq!(flushes(&session), 2);
}

#[test]
fn a_clock_that_cannot_be_set_is_reported_until_it_is_set_and_the_event_told_once() {
    let guest = FakeGuest {
        clock_fails: AtomicBool::new(true),
        ..FakeGuest::default()
    };
    let session = Session::start("clock", guest);
    let mut client = session.hello();

    client.quiesce(1, SOON).unwrap();
    let why = refusal(client.notify(LifecycleEvent::Cloned, 2, WALL));
    assert!(why.contains("wall clock"), "{why}");
    assert_eq!(session.events().cloned(), 1);
    // The quiesce is over all the same.
    assert!(session.writes(&mut client));

    // A host that never read that answer asks again on a new stream, and is not told the
    // restore was applied while the clock is still unset.
    let stream = session.stream();
    let mut again = Client::attach(stream, session.stream(), PROTOCOL_VERSION, 100);
    let why = refusal(again.notify(LifecycleEvent::Cloned, 2, WALL + 1));
    assert!(why.contains("wall clock"), "{why}");
    assert_eq!(clock(&session), [0u64; 0]);

    // The repeat that sets the clock is acknowledged. The event is still told once, and a
    // repeat after that does nothing.
    session.guest.clock_fails.store(false, Ordering::SeqCst);
    again.notify(LifecycleEvent::Cloned, 2, WALL + 2).unwrap();
    again.notify(LifecycleEvent::Cloned, 2, WALL + 3).unwrap();
    assert_eq!(clock(&session), [WALL + 2]);
    assert_eq!(session.events().cloned(), 1);
}

#[test]
fn an_event_that_could_not_be_written_is_not_counted_and_its_repeat_is() {
    let session = Session::start("unwritten", FakeGuest::default());
    let mut client = session.hello();

    let dir = session.events.parent().unwrap();
    fs::write(dir, b"in the way").unwrap();
    let why = refusal(client.notify(LifecycleEvent::Cloned, 2, WALL));
    assert!(why.contains("events file"), "{why}");

    fs::remove_file(dir).unwrap();
    client.notify(LifecycleEvent::Cloned, 2, WALL + 1).unwrap();
    assert_eq!(
        fs::read_to_string(&session.events).unwrap(),
        "cloned 1\nresumed 0\n"
    );
    assert_eq!(clock(&session), [WALL, WALL + 1]);
}

#[test]
fn a_new_stream_attaches_to_the_session_and_the_agent_introduces_itself_once() {
    let session = Session::start("attach", FakeGuest::default());
    drop(session.hello());

    // What a monitor does with the socket a restored machine hands out: no hello, the
    // restore's news first. The introduction the first client never read is still on the
    // stream.
    let restore = 0x5eed_0000_0000_0001;
    let stream = session.stream();
    let mut again = Client::attach(stream, session.stream(), PROTOCOL_VERSION, restore);
    again
        .notify(LifecycleEvent::Resumed, restore, WALL)
        .unwrap();
    assert!(again.agent_info().is_some());
    assert_eq!(again.exec(sh("printf same")).unwrap(), said("same"));

    // A second hello is answered and nothing follows it but the next answer.
    let hello = Msg::Hello {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    let id = again.send(&hello).unwrap();
    assert!(matches!(again.recv().unwrap(), (got, Msg::HelloAck { .. }) if got == id));
    let id = again.send(&Msg::Exec(sh("printf next"))).unwrap();
    assert_eq!(again.recv().unwrap(), (id, Msg::ExecResult(said("next"))));
}

/// A command that prints its name once a file of that name exists.
fn held(session: &Session, name: &str) -> WardenExec {
    let gate = session.tmp.0.join(name);
    sh(&format!(
        "until [ -e '{0}' ]; do sleep 0.02; done; printf {name}; : > '{0}.done'",
        gate.display()
    ))
}

/// Let a [`held`] command go and wait until it has printed.
fn let_go(session: &Session, name: &str) {
    fs::write(session.tmp.0.join(name), b"").expect("open the gate");
    let done = session.tmp.0.join(format!("{name}.done"));
    let until = Instant::now() + WAIT;
    while !done.exists() {
        assert!(Instant::now() < until, "{name} did not finish");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_command_from_before_a_restore_answers_nobody_whatever_ids_the_new_host_uses() {
    let session = Session::start("before", FakeGuest::default());
    let mut before = session.hello();
    // Two commands are running when the machine is saved with no quiesce.
    let first = before.send(&Msg::Exec(held(&session, "first"))).unwrap();
    let second = before.send(&Msg::Exec(held(&session, "second"))).unwrap();
    drop(before);

    // The restored machine's host counts its ids from where the old one did: its commands
    // get the ids of the two still running.
    let restore = 0x5eed_0000_0000_0002;
    let stream = session.stream();
    let mut after = Client::attach(stream, session.stream(), PROTOCOL_VERSION, first - 1);
    after.notify(LifecycleEvent::Cloned, restore, WALL).unwrap();
    let new = after.send(&Msg::Exec(held(&session, "new"))).unwrap();
    assert_eq!(new, first);

    // An old command ends before the new one under its id. The new host reads only what its
    // own commands print.
    let_go(&session, "first");
    let own = after.send(&Msg::Exec(sh("printf own"))).unwrap();
    assert_eq!(own, second);
    assert_eq!(after.recv().unwrap(), (own, Msg::ExecResult(said("own"))));

    // The same after the restore is announced again.
    after.notify(LifecycleEvent::Cloned, restore, WALL).unwrap();
    let_go(&session, "second");
    let again = after.send(&Msg::Exec(sh("printf again"))).unwrap();
    let said_again = Msg::ExecResult(said("again"));
    assert_eq!(after.recv().unwrap(), (again, said_again));
    let_go(&session, "new");
    assert_eq!(after.recv().unwrap(), (new, Msg::ExecResult(said("new"))));
    assert_eq!(session.events().cloned(), 1);
}

#[test]
fn a_command_on_a_machine_that_runs_on_still_answers_its_host() {
    let session = Session::start("runs-on", FakeGuest::default());
    let mut client = session.hello();
    let kept = client.send(&Msg::Exec(held(&session, "kept"))).unwrap();
    // The snapshot was taken with no quiesce and the machine continued: the same host.
    client.release(9).unwrap();
    let_go(&session, "kept");
    assert_eq!(
        client.recv().unwrap(),
        (kept, Msg::ExecResult(said("kept")))
    );
}

/// A peer that reads one frame per scripted answer and writes that answer's bytes.
fn scripted(answers: Vec<Vec<u8>>) -> (UnixStream, thread::JoinHandle<()>) {
    let (mut peer, host) = UnixStream::pair().expect("socket pair");
    host.set_read_timeout(Some(WAIT)).expect("read timeout");
    let served = thread::spawn(move || {
        for answer in answers {
            let mut header = [0u8; FrameHeader::WIRE_LEN];
            if peer.read_exact(&mut header).is_err() {
                return;
            }
            let len = FrameHeader::decode(&header).expect("header").payload_len as usize;
            peer.read_exact(&mut vec![0u8; len]).expect("payload");
            peer.write_all(&answer).expect("answer");
        }
    });
    (host, served)
}

fn frame(id: u64, msg: &Msg) -> Vec<u8> {
    msg.encode_frame_with_version(PROTOCOL_VERSION, id)
        .expect("encode")
}

fn ack() -> Vec<u8> {
    frame(
        1,
        &Msg::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        },
    )
}

fn about(id: u64) -> Vec<u8> {
    let info = Msg::AgentInfo {
        agent_version: "v-test".into(),
        guest_os: "linux".into(),
        guest_arch: "riscv64".into(),
    };
    frame(id, &info)
}

fn hello_with(answers: Vec<Vec<u8>>) -> Result<Client<UnixStream, UnixStream>, ClientError> {
    let (host, served) = scripted(answers);
    let result = Client::hello(host.try_clone().expect("clone"), host);
    served.join().expect("peer thread");
    result
}

#[test]
fn an_agent_that_never_introduces_itself_runs_commands_and_refuses_each_operation_by_name() {
    let unknown = |id| {
        let message = "unsupported control message".into();
        frame(id, &Msg::Error { code: -3, message })
    };
    let (host, served) = scripted(vec![
        ack(),
        frame(2, &Msg::ExecResult(said("old"))),
        unknown(3),
        unknown(4),
        unknown(5),
    ]);
    let mut client = Client::hello(host.try_clone().expect("clone"), host).expect("hello");
    assert_eq!(client.exec(sh("printf old")).unwrap(), said("old"));
    assert_eq!(client.agent_info(), None);
    let refused = [
        client.quiesce(1, SOON),
        client.release(1),
        client.notify(LifecycleEvent::Resumed, 2, WALL),
    ];
    for result in refused {
        assert!(
            matches!(result, Err(ClientError::Refused { code: -3, .. })),
            "{result:?}"
        );
    }
    drop(client);
    served.join().expect("peer thread");
}

#[test]
fn hello_takes_only_this_builds_version_and_keeps_an_introduction_when_one_comes() {
    // In the same write as the acknowledgement: hello does not read on for it.
    let (host, served) = scripted(vec![
        [ack(), about(0)].concat(),
        frame(2, &Msg::ExecResult(said("new"))),
    ]);
    let mut client = Client::hello(host.try_clone().expect("clone"), host).expect("hello");
    assert_eq!(client.agent_info(), None);
    assert_eq!(client.exec(sh("printf new")).unwrap(), said("new"));
    let info = client.agent_info().expect("the introduction");
    assert_eq!(
        (info.agent_version.as_str(), info.guest_arch.as_str()),
        ("v-test", "riscv64")
    );
    drop(client);
    served.join().expect("peer thread");

    let other_version = frame(
        1,
        &Msg::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION + 1,
        },
    );
    let refused = frame(
        1,
        &Msg::Error {
            code: -3,
            message: "no mutually supported protocol version".into(),
        },
    );
    let protocol = |answers: Vec<Vec<u8>>| match hello_with(answers) {
        Err(ClientError::Protocol(why)) => why,
        other => panic!("expected a protocol error, got {:?}", other.map(drop)),
    };
    assert!(protocol(vec![other_version]).contains("expected HelloAck at this build's version"));
    // The introduction is unsolicited: one that claims to answer the hello is not it.
    assert!(protocol(vec![about(1)]).contains("got AgentInfo"));
    assert!(matches!(
        hello_with(vec![refused]),
        Err(ClientError::Refused { code: -3, .. })
    ));
    // The peer goes away after its introduction, after frames that answer something else,
    // and without a word.
    let not_the_answer = [frame(2, &Msg::GuestReady), frame(0, &Msg::GuestReady)].concat();
    for answers in [vec![about(0)], vec![not_the_answer], vec![Vec::new()]] {
        match hello_with(answers) {
            Err(ClientError::Io(e)) => assert_eq!(e.kind(), ErrorKind::UnexpectedEof),
            other => panic!("expected end of stream, got {:?}", other.map(drop)),
        }
    }
}

#[test]
fn an_answer_of_the_wrong_kind_is_a_protocol_error_and_a_frame_that_is_no_answer_is_passed_over() {
    let (host, served) = scripted(vec![
        frame(7, &Msg::LifecycleAck),
        frame(8, &Msg::Quiesced),
        // An answer to a request this client never made, one to a request it gave up on,
        // something unasked, and then this request's own.
        [
            frame(2, &Msg::ExecResult(said("before the save"))),
            frame(7, &Msg::Quiesced),
            frame(0, &Msg::GuestReady),
            frame(9, &Msg::LifecycleAck),
        ]
        .concat(),
        b"not a frame header, twenty-four bytes".to_vec(),
    ]);
    let stream = host.try_clone().expect("clone");
    let mut client = Client::attach(stream, host, PROTOCOL_VERSION, 7);
    let protocol = |result: Result<(), ClientError>| match result {
        Err(ClientError::Protocol(why)) => why,
        other => panic!("expected a protocol error, got {other:?}"),
    };
    assert!(protocol(client.quiesce(1, SOON)).contains("expected Quiesced, got LifecycleAck"));
    assert!(protocol(client.release(1)).contains("expected LifecycleAck, got Quiesced"));
    client.notify(LifecycleEvent::Cloned, 2, WALL).unwrap();
    assert!(protocol(client.exec(sh("true")).map(drop)).contains("invalid frame header"));
    let (reader, _writer) = client.into_parts();
    drop(reader);
    served.join().expect("peer thread");
}

#[test]
fn the_events_file_is_replaced_whole_and_its_directory_made() {
    let session = Session::start("events", FakeGuest::default());
    let mut client = session.hello();
    assert!(!session.events.parent().unwrap().exists());
    for n in 1..=3u64 {
        client.notify(LifecycleEvent::Cloned, n, WALL + n).unwrap();
        assert_eq!(session.events().cloned(), n);
    }
    let left: Vec<_> = fs::read_dir(session.events.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, [Path::new("events").as_os_str()]);
}
