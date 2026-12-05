#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use rvisor_guest::agent::{
    AgentConfig, AgentError, CONTROL_ERR_INVALID_STATE, CONTROL_ERR_MALFORMED_FRAME, serve,
};
use rvisor_protocol::{
    FrameHeader, LifecycleEvent, PROTOCOL_VERSION, RuntimeControlMessage as Msg, RuntimeExec,
    RuntimeExecOutputSlice, RuntimeExecResult, RuntimeExecStart, RuntimeExecState,
    RuntimeExecStatus, RuntimeExecStreamEvent, RuntimeExecStreamKind,
};

const WAIT_DEADLINE: Duration = Duration::from_secs(10);
const ERRNO_ENOENT: i32 = -Errno::NOENT.raw_os_error();
const ERRNO_EBUSY: i32 = -Errno::BUSY.raw_os_error();
const ERRNO_EINVAL: i32 = -Errno::INVAL.raw_os_error();
const ERRNO_ETIMEDOUT: i32 = -Errno::TIMEDOUT.raw_os_error();

fn require_sh() -> bool {
    if Path::new("/bin/sh").is_file() {
        true
    } else {
        eprintln!("skipping test: /bin/sh is missing");
        false
    }
}

fn sh_start(script: &str, detached: bool, stream: bool, timeout_ms: u64) -> RuntimeExecStart {
    RuntimeExecStart {
        exec: RuntimeExec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms,
        },
        detached,
        stream,
        max_output_buffer_bytes: 0,
        stdin: None,
    }
}

struct AgentSession {
    client: Option<UnixStream>,
    done_rx: mpsc::Receiver<Result<(), AgentError>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AgentSession {
    fn start(config: AgentConfig) -> Self {
        let (server, client) = UnixStream::pair().expect("UnixStream::pair");
        let server_writer = server.try_clone().expect("clone server stream");
        client
            .set_read_timeout(Some(WAIT_DEADLINE))
            .expect("set_read_timeout");
        client
            .set_write_timeout(Some(WAIT_DEADLINE))
            .expect("set_write_timeout");
        let (tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(serve(server, server_writer, config));
        });
        Self {
            client: Some(client),
            done_rx,
            handle: Some(handle),
        }
    }

    fn client(&mut self) -> &mut UnixStream {
        self.client.as_mut().expect("client stream already closed")
    }

    fn handshake(&mut self) -> u16 {
        self.send(
            PROTOCOL_VERSION,
            1,
            &Msg::Hello {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, 1);
        let version = match msg {
            Msg::HelloAck {
                negotiated_protocol_version,
            } => negotiated_protocol_version,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        let (info_hdr, info_msg) = self.recv();
        assert_eq!(info_hdr.correlation_id, 0);
        assert!(matches!(info_msg, Msg::AgentInfo { .. }));
        version
    }

    fn send(&mut self, version: u16, corr_id: u64, msg: &Msg) {
        let bytes = msg
            .encode_frame_with_version(version, corr_id)
            .expect("encode frame");
        self.client().write_all(&bytes).expect("write frame");
        self.client().flush().expect("flush frame");
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.client().write_all(bytes).expect("write raw frame");
        self.client().flush().expect("flush raw frame");
    }

    fn recv(&mut self) -> (FrameHeader, Msg) {
        recv_frame(self.client()).expect("expected frame before EOF")
    }

    fn exec_start(&mut self, ver: u16, corr_id: u64, req: RuntimeExecStart) -> (u64, u32) {
        self.send(ver, corr_id, &Msg::ExecStart(req));
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            Msg::ExecStarted { exec_id, pid } => (exec_id, pid),
            other => panic!("expected ExecStarted, got {other:?}"),
        }
    }

    fn exec_poll(&mut self, ver: u16, corr_id: u64, exec_id: u64) -> RuntimeExecStatus {
        self.send(ver, corr_id, &Msg::ExecPoll { exec_id });
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            Msg::ExecStatus(status) => status,
            other => panic!("expected ExecStatus, got {other:?}"),
        }
    }

    fn exec_output(
        &mut self,
        ver: u16,
        corr_id: u64,
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
    ) -> RuntimeExecOutputSlice {
        self.send(
            ver,
            corr_id,
            &Msg::ExecOutput {
                exec_id,
                stdout_offset,
                stderr_offset,
                max_bytes,
            },
        );
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            Msg::ExecOutputSlice(slice) => slice,
            other => panic!("expected ExecOutputSlice, got {other:?}"),
        }
    }

    fn exec_kill(&mut self, ver: u16, corr_id: u64, exec_id: u64, signo: i32) {
        self.send(ver, corr_id, &Msg::ExecKill { exec_id, signo });
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, corr_id);
        assert_eq!(msg, Msg::ExecKillAck);
    }

    fn wait_terminal(&mut self, ver: u16, exec_id: u64, next_corr: &mut u64) -> RuntimeExecStatus {
        let deadline = Instant::now() + WAIT_DEADLINE;
        loop {
            let corr = *next_corr;
            *next_corr += 1;
            let status = self.exec_poll(ver, corr, exec_id);
            if !matches!(status.state, RuntimeExecState::Running { .. }) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "exec {exec_id} did not reach terminal state within {WAIT_DEADLINE:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn close_and_join_timeout(mut self, timeout: Duration) -> Result<(), AgentError> {
        drop(self.client.take());
        let handle = self.handle.take();
        let res = self
            .done_rx
            .recv_timeout(timeout)
            .unwrap_or_else(|_| panic!("serve did not exit within {timeout:?} after peer EOF"));
        if let Some(h) = handle {
            let _ = h.join();
        }
        res
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn recv_frame<R: Read>(reader: &mut R) -> Option<(FrameHeader, Msg)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut off = 0usize;
    while off < hdr_buf.len() {
        match reader.read(&mut hdr_buf[off..]) {
            Ok(0) if off == 0 => return None,
            Ok(0) => panic!("unexpected EOF in frame header"),
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => panic!("read frame header failed: {e}"),
        }
    }
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    reader.read_exact(&mut payload).expect("read frame payload");
    let msg = Msg::decode_payload(hdr.version, hdr.msg_type, &payload).expect("decode payload");
    Some((hdr, msg))
}

fn wait_pid_gone(raw_pid: u32) {
    let Some(pid) = Pid::from_raw(raw_pid as i32) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "pid {raw_pid} did not terminate within 5s"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn detached_exec_poll_incremental_output_and_kill() {
    if !require_sh() {
        return;
    }
    let mut sess = AgentSession::start(AgentConfig::default());
    let ver = sess.handshake();

    let (exec_id, pid) = sess.exec_start(
        ver,
        10,
        sh_start(
            "printf 'alpha-beta-gamma'; printf 'err-one' >&2; exec sleep 60",
            true,
            false,
            5_000,
        ),
    );
    assert_eq!(exec_id, 1);
    assert!(pid > 0);

    // Wait until initial stdout and stderr bytes are buffered while still Running.
    let mut corr = 11u64;
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        let st = sess.exec_poll(ver, corr, exec_id);
        corr += 1;
        assert_eq!(st.state, RuntimeExecState::Running { pid });
        if st.stdout_bytes >= 16 && st.stderr_bytes >= 7 {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for output");
        thread::sleep(Duration::from_millis(10));
    }

    // Incremental output pagination on stdout and stderr.
    let s1 = sess.exec_output(ver, corr, exec_id, 0, 0, 6);
    corr += 1;
    assert_eq!(s1.stdout, b"alpha-");
    assert_eq!((s1.stdout_offset, s1.stdout_next_offset), (0, 6));
    assert_eq!(s1.stderr, b"err-on");
    assert_eq!((s1.stderr_offset, s1.stderr_next_offset), (0, 6));
    assert!(!s1.done);

    let s2 = sess.exec_output(
        ver,
        corr,
        exec_id,
        s1.stdout_next_offset,
        s1.stderr_next_offset,
        64,
    );
    corr += 1;
    assert_eq!(s2.stdout, b"beta-gamma");
    assert_eq!((s2.stdout_offset, s2.stdout_next_offset), (6, 16));
    assert_eq!(s2.stderr, b"e");
    assert_eq!((s2.stderr_offset, s2.stderr_next_offset), (6, 7));
    assert!(!s2.done);

    // Kill with SIGKILL (9) and verify Exited { signal: Some(9) }.
    sess.exec_kill(ver, corr, exec_id, 9);
    corr += 1;
    let terminal = sess.wait_terminal(ver, exec_id, &mut corr);
    assert_eq!(
        terminal.state,
        RuntimeExecState::Exited {
            exit_code: 137,
            signal: Some(9),
        }
    );

    // Killing an already-terminal exec is idempotent.
    sess.exec_kill(ver, corr, exec_id, 15);
    corr += 1;

    // Post-exit output slice reports done=true.
    let s3 = sess.exec_output(ver, corr, exec_id, 16, 7, 64);
    assert!(s3.stdout.is_empty());
    assert!(s3.stderr.is_empty());
    assert!(s3.done);

    assert!(sess.close_and_join_timeout(WAIT_DEADLINE).is_ok());
}

#[test]
fn live_stream_on_exec_start_and_late_subscribe() {
    if !require_sh() {
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-guest-exec-handle-")
        .tempdir()
        .expect("tempdir");
    let gate = tmp.path().join("go");

    let mut sess = AgentSession::start(AgentConfig::default());
    let ver = sess.handshake();

    // 1. ExecStart { stream: true } receives ExecStarted then Chunks then Done under same corr_id.
    let (stream_id, _) = sess.exec_start(
        ver,
        20,
        sh_start(
            "printf 'hello-stream'; printf 'err-stream' >&2",
            false,
            true,
            5_000,
        ),
    );
    let mut got_stdout = Vec::new();
    let mut got_stderr = Vec::new();
    let mut saw_done = false;
    while !saw_done {
        let (hdr, msg) = sess.recv();
        assert_eq!(hdr.correlation_id, 20);
        match msg {
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id,
                stream: RuntimeExecStreamKind::Stdout,
                offset,
                data,
            }) => {
                assert_eq!(exec_id, stream_id);
                assert_eq!(offset, got_stdout.len() as u64);
                got_stdout.extend_from_slice(&data);
            }
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id,
                stream: RuntimeExecStreamKind::Stderr,
                offset,
                data,
            }) => {
                assert_eq!(exec_id, stream_id);
                assert_eq!(offset, got_stderr.len() as u64);
                got_stderr.extend_from_slice(&data);
            }
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { exec_id, state }) => {
                assert_eq!(exec_id, stream_id);
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 0,
                        signal: None,
                    }
                );
                saw_done = true;
            }
            other => panic!("unexpected frame during ExecStart stream: {other:?}"),
        }
    }
    assert_eq!(got_stdout, b"hello-stream");
    assert_eq!(got_stderr, b"err-stream");

    // 2. Late ExecSubscribe from offset 0 AND mid-stream offset 5 across replay -> live transition.
    let script = format!(
        "printf '0123456789'; while [ ! -f '{}' ]; do sleep 0.01; done; printf 'abcdefghij'",
        gate.display()
    );
    let (late_id, _) = sess.exec_start(ver, 30, sh_start(&script, true, false, 5_000));

    let mut corr = 31u64;
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        let st = sess.exec_poll(ver, corr, late_id);
        corr += 1;
        if st.stdout_bytes >= 10 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for first batch"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Subscribe from offset 0 (corr 40) and mid-stream offset 5 (corr 41).
    sess.send(
        ver,
        40,
        &Msg::ExecSubscribe {
            exec_id: late_id,
            stdout_offset: 0,
            stderr_offset: 0,
        },
    );
    sess.send(
        ver,
        41,
        &Msg::ExecSubscribe {
            exec_id: late_id,
            stdout_offset: 5,
            stderr_offset: 0,
        },
    );

    // Release the second half of output.
    fs::write(&gate, b"go").expect("write gate file");

    let mut sub0 = Vec::new();
    let mut sub5 = Vec::new();
    let mut sub0_done = false;
    let mut sub5_done = false;
    while !sub0_done || !sub5_done {
        let (hdr, msg) = sess.recv();
        match (hdr.correlation_id, msg) {
            (
                40,
                Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                    exec_id,
                    stream: RuntimeExecStreamKind::Stdout,
                    offset,
                    data,
                }),
            ) => {
                assert_eq!(exec_id, late_id);
                assert_eq!(offset, sub0.len() as u64);
                sub0.extend_from_slice(&data);
            }
            (40, Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { exec_id, state })) => {
                assert_eq!(exec_id, late_id);
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 0,
                        signal: None,
                    }
                );
                sub0_done = true;
            }
            (
                41,
                Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                    exec_id,
                    stream: RuntimeExecStreamKind::Stdout,
                    offset,
                    data,
                }),
            ) => {
                assert_eq!(exec_id, late_id);
                assert_eq!(offset, 5 + sub5.len() as u64);
                sub5.extend_from_slice(&data);
            }
            (41, Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { exec_id, state })) => {
                assert_eq!(exec_id, late_id);
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 0,
                        signal: None,
                    }
                );
                sub5_done = true;
            }
            other => panic!("unexpected subscribe frame: {other:?}"),
        }
    }
    assert_eq!(sub0, b"0123456789abcdefghij");
    assert_eq!(sub5, b"56789abcdefghij");

    assert!(sess.close_and_join_timeout(WAIT_DEADLINE).is_ok());
}

#[test]
fn small_output_ring_truncation_reported_in_status_output_and_subscribe() {
    if !require_sh() {
        return;
    }
    let mut sess = AgentSession::start(AgentConfig::default());
    let ver = sess.handshake();

    let mut req = sh_start(
        "dd if=/dev/zero bs=1024 count=12 2>/dev/null | tr '\\0' 'X'",
        false,
        false,
        5_000,
    );
    req.max_output_buffer_bytes = 4096;
    let (exec_id, _) = sess.exec_start(ver, 50, req);

    let mut corr = 51u64;
    let status = sess.wait_terminal(ver, exec_id, &mut corr);
    assert_eq!(
        status.state,
        RuntimeExecState::Exited {
            exit_code: 0,
            signal: None,
        }
    );
    assert_eq!(status.stdout_bytes, 12 * 1024);
    assert_eq!(status.stdout_dropped_bytes, 8 * 1024);

    // ExecOutput from 0 clamps to stdout_dropped_bytes.
    let slice = sess.exec_output(ver, corr, exec_id, 0, 0, 0);
    corr += 1;
    assert_eq!(slice.stdout_offset, 8 * 1024);
    assert_eq!(slice.stdout_next_offset, 12 * 1024);
    assert_eq!(slice.stdout.len(), 4096);
    assert!(slice.stdout.iter().all(|&b| b == b'X'));
    assert!(slice.done);

    // ExecSubscribe from 0 delivers Truncated before Chunk and Done.
    sess.send(
        ver,
        corr,
        &Msg::ExecSubscribe {
            exec_id,
            stdout_offset: 0,
            stderr_offset: 0,
        },
    );
    let mut saw_truncated = false;
    let mut cursor = 0u64;
    let mut received = 0usize;
    loop {
        let (hdr, msg) = sess.recv();
        assert_eq!(hdr.correlation_id, corr);
        match msg {
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Truncated {
                exec_id: id,
                stream: RuntimeExecStreamKind::Stdout,
                dropped_until,
            }) => {
                assert_eq!(id, exec_id);
                assert_eq!(dropped_until, 8 * 1024);
                assert!(!saw_truncated);
                assert_eq!(received, 0);
                saw_truncated = true;
                cursor = dropped_until;
            }
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id: id,
                stream: RuntimeExecStreamKind::Stdout,
                offset,
                data,
            }) => {
                assert_eq!(id, exec_id);
                assert!(saw_truncated, "Truncated must arrive before Chunk");
                assert_eq!(offset, cursor);
                cursor += data.len() as u64;
                received += data.len();
            }
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { exec_id: id, state }) => {
                assert_eq!(id, exec_id);
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 0,
                        signal: None,
                    }
                );
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(saw_truncated);
    assert_eq!(received, 4096);
    assert_eq!(cursor, 12 * 1024);

    assert!(sess.close_and_join_timeout(WAIT_DEADLINE).is_ok());
}

#[test]
fn non_detached_timeout_fails_with_etimedout_and_cleans_up_process_group() {
    if !require_sh() {
        return;
    }
    let mut sess = AgentSession::start(AgentConfig::default());
    let ver = sess.handshake();

    let (exec_id, pid) = sess.exec_start(ver, 60, sh_start("exec sleep 60", false, true, 100));

    let mut done_state = None;
    while done_state.is_none() {
        let (hdr, msg) = sess.recv();
        assert_eq!(hdr.correlation_id, 60);
        if let Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { exec_id: id, state }) = msg {
            assert_eq!(id, exec_id);
            done_state = Some(state);
        }
    }
    assert!(
        matches!(done_state, Some(RuntimeExecState::Failed { code, .. }) if code == ERRNO_ETIMEDOUT),
        "expected Failed(-ETIMEDOUT), got {done_state:?}"
    );
    wait_pid_gone(pid);

    assert!(sess.close_and_join_timeout(WAIT_DEADLINE).is_ok());
}

#[test]
fn error_paths_concurrency_quiesce_and_eof_cleanup() {
    if !require_sh() {
        return;
    }
    let cfg = AgentConfig {
        max_concurrent_execs: 1,
        ..AgentConfig::default()
    };
    let mut sess = AgentSession::start(cfg);
    let ver = sess.handshake();

    // Unknown exec_id -> -ENOENT across all handle ops.
    for (corr, req) in [
        (70, Msg::ExecPoll { exec_id: 999 }),
        (
            71,
            Msg::ExecOutput {
                exec_id: 999,
                stdout_offset: 0,
                stderr_offset: 0,
                max_bytes: 0,
            },
        ),
        (
            72,
            Msg::ExecKill {
                exec_id: 999,
                signo: 15,
            },
        ),
        (
            73,
            Msg::ExecSubscribe {
                exec_id: 999,
                stdout_offset: 0,
                stderr_offset: 0,
            },
        ),
    ] {
        sess.send(ver, corr, &req);
        let (hdr, msg) = sess.recv();
        assert_eq!(hdr.correlation_id, corr);
        assert!(
            matches!(msg, Msg::Error { code, .. } if code == ERRNO_ENOENT),
            "expected -ENOENT for corr {corr}, got {msg:?}"
        );
    }

    // Raw ExecKill frame with out-of-range signo=0 -> CONTROL_ERR_MALFORMED_FRAME.
    let mut raw_kill = Msg::ExecKill {
        exec_id: 1,
        signo: 15,
    }
    .encode_frame_with_version(ver, 74)
    .expect("encode kill");
    let len = raw_kill.len();
    raw_kill[len - 4..len].copy_from_slice(&0i32.to_le_bytes());
    sess.send_raw(&raw_kill);
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, 74);
    assert!(
        matches!(msg, Msg::Error { code, .. } if code == CONTROL_ERR_MALFORMED_FRAME),
        "expected CONTROL_ERR_MALFORMED_FRAME for signo=0, got {msg:?}"
    );

    // Unsupported real-time signal number (40) -> -EINVAL.
    sess.send(
        ver,
        75,
        &Msg::ExecKill {
            exec_id: 1,
            signo: 40,
        },
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, 75);
    assert!(
        matches!(msg, Msg::Error { code, .. } if code == ERRNO_EINVAL),
        "expected -EINVAL for unsupported signo=40, got {msg:?}"
    );

    // Fill the single concurrency slot with a detached exec.
    let (running_id, _) = sess.exec_start(ver, 80, sh_start("exec sleep 60", true, false, 5_000));

    // Second ExecStart is rejected with -EBUSY.
    sess.send(
        ver,
        81,
        &Msg::ExecStart(sh_start("true", false, false, 5_000)),
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, 81);
    assert!(
        matches!(msg, Msg::Error { code, .. } if code == ERRNO_EBUSY),
        "expected -EBUSY for second ExecStart, got {msg:?}"
    );

    // Legacy Msg::Exec shares the same slot and is also rejected with -EBUSY.
    sess.send(
        ver,
        82,
        &Msg::Exec(RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 5_000,
        }),
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, 82);
    assert!(
        matches!(msg, Msg::ExecResult(RuntimeExecResult::Failed { code, .. }) if code == ERRNO_EBUSY),
        "expected -EBUSY for legacy Exec, got {msg:?}"
    );

    // Quiesce is refused while a managed exec is running.
    sess.send(
        ver,
        83,
        &Msg::Quiesce {
            operation_id: 1001,
            timeout_ms: 5_000,
        },
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, 83);
    assert!(
        matches!(msg, Msg::Error { code, .. } if code == CONTROL_ERR_INVALID_STATE),
        "expected Quiesce refusal while managed exec running, got {msg:?}"
    );

    // Kill the running exec and wait until it exits; Quiesce now succeeds.
    sess.exec_kill(ver, 84, running_id, 9);
    let mut corr = 85u64;
    let _ = sess.wait_terminal(ver, running_id, &mut corr);

    sess.send(
        ver,
        corr,
        &Msg::Quiesce {
            operation_id: 1002,
            timeout_ms: 5_000,
        },
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, corr);
    assert_eq!(msg, Msg::Quiesced);
    corr += 1;

    sess.send(
        ver,
        corr,
        &Msg::Lifecycle {
            event: LifecycleEvent::Continued,
            operation_id: 1002,
            wall_time_unix_ns: 0,
        },
    );
    let (hdr, msg) = sess.recv();
    assert_eq!(hdr.correlation_id, corr);
    assert_eq!(msg, Msg::LifecycleAck);
    corr += 1;

    // Start another detached sleeping exec and close the session (EOF) while it runs:
    // serve must kill/reap the child and exit cleanly without hanging.
    let (_eof_id, eof_pid) =
        sess.exec_start(ver, corr, sh_start("exec sleep 60", true, true, 5_000));
    assert!(sess.close_and_join_timeout(WAIT_DEADLINE).is_ok());
    wait_pid_gone(eof_pid);
}
