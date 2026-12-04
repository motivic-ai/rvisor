use std::io::{self, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use rvisor_guest::agent::{AgentConfig, AgentError, serve};
use rvisor_protocol::{
    FrameHeader, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, WardenControlMessage,
};

use crate::harness::{
    LONG_TIMEOUT_MS, PidGuard, TempDir, WAIT_DEADLINE, agent_info, assert_pid_gone, make_fifo,
    parse_pid, release_fifo, require_sh, send_default_frame, send_frame, sh_exec, wait_for_file,
};

struct FailMidFrameState {
    bytes: Vec<u8>,
    armed: bool,
    remaining_before_fail: usize,
    failed: bool,
    calls_after_fail: usize,
}

#[derive(Clone)]
struct FailMidFrameWriter {
    inner: Arc<(Mutex<FailMidFrameState>, Condvar)>,
}

impl FailMidFrameWriter {
    fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(FailMidFrameState {
                    bytes: Vec::new(),
                    armed: false,
                    remaining_before_fail: 0,
                    failed: false,
                    calls_after_fail: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    fn wait_for_bytes(&self, min_len: usize) -> Vec<u8> {
        let (mu, cv) = &*self.inner;
        let mut g = mu.lock().unwrap();
        let deadline = Instant::now() + WAIT_DEADLINE;
        while g.bytes.len() < min_len {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for writer bytes");
            g = cv.wait_timeout(g, rem).unwrap().0;
        }
        g.bytes.clone()
    }

    fn arm_mid_frame_failure(&self, partial_bytes: usize) {
        let (mu, _) = &*self.inner;
        let mut g = mu.lock().unwrap();
        g.armed = true;
        g.remaining_before_fail = partial_bytes;
    }

    fn wait_for_failure(&self) {
        let (mu, cv) = &*self.inner;
        let mut g = mu.lock().unwrap();
        let deadline = Instant::now() + WAIT_DEADLINE;
        while !g.failed {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for writer failure");
            g = cv.wait_timeout(g, rem).unwrap().0;
        }
    }
}

impl Write for FailMidFrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (mu, cv) = &*self.inner;
        let mut g = mu.lock().unwrap();
        if g.failed {
            g.calls_after_fail += 1;
            return Err(io::Error::new(ErrorKind::BrokenPipe, "already failed"));
        }
        if !g.armed {
            g.bytes.extend_from_slice(buf);
            cv.notify_all();
            return Ok(buf.len());
        }
        if g.remaining_before_fail > 0 {
            let take = buf.len().min(g.remaining_before_fail);
            g.bytes.extend_from_slice(&buf[..take]);
            g.remaining_before_fail -= take;
            cv.notify_all();
            return Ok(take);
        }
        g.failed = true;
        cv.notify_all();
        Err(io::Error::new(
            ErrorKind::BrokenPipe,
            "injected mid-frame failure",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        let (mu, _) = &*self.inner;
        let mut g = mu.lock().unwrap();
        if g.failed {
            g.calls_after_fail += 1;
            return Err(io::Error::new(ErrorKind::BrokenPipe, "already failed"));
        }
        Ok(())
    }
}

#[test]
fn writer_failure_mid_frame_poisons_and_cancels_in_flight() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("writer-fail");
    let gate1 = tmp.path().join("gate1.fifo");
    let gate2 = tmp.path().join("gate2.fifo");
    let pid1_file = tmp.path().join("pid1");
    let pid2_file = tmp.path().join("pid2");
    make_fifo(&gate1);
    make_fifo(&gate2);

    let (server_reader, mut client_writer) = UnixStream::pair().expect("UnixStream::pair");
    client_writer
        .set_write_timeout(Some(WAIT_DEADLINE))
        .expect("set_write_timeout");
    let fail_writer = FailMidFrameWriter::new();
    let writer_for_serve = fail_writer.clone();

    let handle =
        thread::spawn(move || serve(server_reader, writer_for_serve, AgentConfig::default()));

    // Complete Hello handshake before arming failure.
    send_default_frame(
        &mut client_writer,
        1,
        &WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    let ack_len = FrameHeader::WIRE_LEN + 2;
    let intro = agent_info()
        .encode_frame_with_version(PROTOCOL_VERSION, 0)
        .expect("encode AgentInfo");
    let ack_bytes = fail_writer.wait_for_bytes(ack_len + intro.len());
    assert_eq!(ack_bytes[ack_len..], intro[..]);
    let (ack_hdr, ack_msg) =
        WardenControlMessage::decode_frame(&ack_bytes[..ack_len]).expect("HelloAck");
    assert_eq!(ack_hdr.correlation_id, 1);
    let ver = match ack_msg {
        WardenControlMessage::HelloAck {
            negotiated_protocol_version,
        } => negotiated_protocol_version,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    let hello_ack_len = ack_bytes.len();

    // Arm writer to fail after writing 8 bytes of the next frame.
    const PARTIAL_LEN: usize = 8;
    fail_writer.arm_mid_frame_failure(PARTIAL_LEN);

    let mut guards = PidGuard::new();
    for (corr, pid_file, gate) in [(10u64, &pid1_file, &gate1), (11u64, &pid2_file, &gate2)] {
        let script = format!(
            "printf '%s\\n' \"$$\" > '{p}.tmp' && mv '{p}.tmp' '{p}'; read _ < '{g}'; printf done",
            p = pid_file.display(),
            g = gate.display(),
        );
        send_frame(
            &mut client_writer,
            ver,
            corr,
            &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );
    }

    let pid1 = parse_pid(&wait_for_file(&pid1_file, WAIT_DEADLINE));
    let pid2 = parse_pid(&wait_for_file(&pid2_file, WAIT_DEADLINE));
    guards.track(pid1);
    guards.track(pid2);

    // Let exec 1 complete so its reply triggers the mid-frame write failure while exec 2 is in flight.
    release_fifo(&gate1);
    fail_writer.wait_for_failure();

    // Both children must be cancelled and reaped promptly (even without unblocking gate2).
    assert_pid_gone(pid1, WAIT_DEADLINE);
    assert_pid_gone(pid2, WAIT_DEADLINE);

    // Sending another message or closing ends the session with AgentError::Io and writes nothing more.
    send_frame(
        &mut client_writer,
        ver,
        12,
        &WardenControlMessage::QueryStatus,
    );
    drop(client_writer);

    let res = handle.join().expect("serve thread panicked");
    assert!(
        matches!(res, Err(AgentError::Io(_))),
        "expected AgentError::Io after writer failure, got {res:?}"
    );

    let state = fail_writer.inner.0.lock().unwrap();
    assert!(state.failed);
    assert_eq!(
        state.calls_after_fail, 0,
        "no write or flush may be attempted after the first failure"
    );
    assert_eq!(
        state.bytes.len(),
        hello_ack_len + PARTIAL_LEN,
        "no further bytes may be written after partial frame failure"
    );
}
