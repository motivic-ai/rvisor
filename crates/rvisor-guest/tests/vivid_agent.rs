#![forbid(unsafe_code)]

//! Integration tests for the transport-neutral Vivid guest agent core and `rvisor-vivid-agent`.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, getpgid, getpgrp, kill_process, setpgid, test_kill_process};
use rvisor_guest::BINARY_VERSION_TAG;
use rvisor_guest::agent::{
    AgentConfig, AgentError, CONTROL_ERR_MALFORMED_FRAME, CONTROL_ERR_PAYLOAD_TOO_LARGE,
    CONTROL_ERR_UNEXPECTED_MESSAGE, serve,
};
use rvisor_protocol::{
    DEFAULT_EXEC_TIMEOUT_MS, FrameHeader, MAX_EXEC_OUTPUT_BYTES, MAX_EXEC_TIMEOUT_MS,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, WardenControlMessage, WardenExec,
    WardenExecResult,
};

const LONG_TIMEOUT_MS: u64 = 30_000;
const SHORT_TIMEOUT_MS: u64 = 1_500;
const WAIT_DEADLINE: Duration = Duration::from_secs(10);
const CANCEL_DEADLINE: Duration = Duration::from_secs(5);

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn require_sh() -> bool {
    if Path::new("/bin/sh").is_file() {
        true
    } else {
        eprintln!("skipping test: /bin/sh is missing");
        false
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-agent-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn inner_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    fn wait(mut self) -> std::process::ExitStatus {
        self.0
            .take()
            .expect("child already taken")
            .wait()
            .expect("wait child")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct PidGuard(Vec<Pid>);

impl PidGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, pid: Pid) {
        self.0.push(pid);
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

struct AgentSession {
    client: Option<UnixStream>,
    introduced: bool,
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
            introduced: false,
            done_rx,
            handle: Some(handle),
        }
    }

    fn client(&mut self) -> &mut UnixStream {
        self.client.as_mut().expect("client stream already closed")
    }

    fn handshake(&mut self, correlation_id: u64) -> u16 {
        send_default_frame(
            self.client(),
            correlation_id,
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = recv_frame(self.client()).expect("expected HelloAck frame");
        assert_eq!(hdr.correlation_id, correlation_id);
        let version = match msg {
            WardenControlMessage::HelloAck {
                negotiated_protocol_version,
            } => {
                assert_eq!(hdr.version, negotiated_protocol_version);
                assert!(negotiated_protocol_version >= PROTOCOL_VERSION);
                negotiated_protocol_version
            }
            other => panic!("expected HelloAck, got {other:?}"),
        };
        // The agent says what it is once, after the first HelloAck of the session.
        if !std::mem::replace(&mut self.introduced, true) {
            let (hdr, msg) = recv_frame(self.client()).expect("expected AgentInfo frame");
            assert_eq!((hdr.correlation_id, hdr.version), (0, version));
            assert_eq!(msg, agent_info());
        }
        version
    }

    fn send(&mut self, version: u16, corr_id: u64, msg: &WardenControlMessage) {
        send_frame(self.client(), version, corr_id, msg);
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.client().write_all(bytes).expect("write raw bytes");
        self.client().flush().expect("flush raw bytes");
    }

    fn recv_exec(&mut self, corr_id: u64) -> WardenExecResult {
        let (hdr, msg) = recv_frame(self.client()).expect("expected ExecResult frame");
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            WardenControlMessage::ExecResult(res) => res,
            other => panic!("expected ExecResult, got {other:?}"),
        }
    }

    fn exec(&mut self, version: u16, corr_id: u64, req: WardenExec) -> WardenExecResult {
        self.send(version, corr_id, &WardenControlMessage::Exec(req));
        self.recv_exec(corr_id)
    }

    fn recv_error_code(&mut self, corr_id: u64) -> i32 {
        let (hdr, msg) = recv_frame(self.client()).expect("expected Error frame");
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            WardenControlMessage::Error { code, .. } => code,
            other => panic!("expected Error frame, got {other:?}"),
        }
    }

    fn close_and_join(mut self) -> Result<(), AgentError> {
        drop(self.client.take());
        let res = self.done_rx.recv().expect("agent thread panicked");
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        res
    }

    fn close_and_join_timeout(mut self, timeout: Duration, label: &str) -> Result<(), AgentError> {
        drop(self.client.take());
        let handle = self.handle.take();
        let res = self.done_rx.recv_timeout(timeout).unwrap_or_else(|_| {
            panic!("serve did not return within {timeout:?} after peer closed ({label})")
        });
        if let Some(h) = handle {
            let _ = h.join();
        }
        res
    }

    fn expect_eof_and_malformed(mut self) {
        assert!(
            recv_frame(self.client()).is_none(),
            "expected EOF after fatal frame error"
        );
        assert!(matches!(
            self.close_and_join(),
            Err(AgentError::MalformedFrame(_))
        ));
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

fn agent_info() -> WardenControlMessage {
    WardenControlMessage::AgentInfo {
        agent_version: BINARY_VERSION_TAG.to_owned(),
        guest_os: std::env::consts::OS.to_owned(),
        guest_arch: std::env::consts::ARCH.to_owned(),
    }
}

fn send_default_frame<W: Write>(writer: &mut W, corr_id: u64, msg: &WardenControlMessage) {
    let bytes = msg.encode_frame(corr_id).expect("encode_frame");
    writer.write_all(&bytes).expect("write frame");
    writer.flush().expect("flush frame");
}

fn send_frame<W: Write>(writer: &mut W, version: u16, corr_id: u64, msg: &WardenControlMessage) {
    let bytes = msg
        .encode_frame_with_version(version, corr_id)
        .expect("encode_frame_with_version");
    writer.write_all(&bytes).expect("write frame");
    writer.flush().expect("flush frame");
}

fn recv_frame<R: Read>(reader: &mut R) -> Option<(FrameHeader, WardenControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0usize;
    while read < FrameHeader::WIRE_LEN {
        match reader.read(&mut hdr_buf[read..]) {
            Ok(0) if read == 0 => return None,
            Ok(0) => panic!("truncated header after {read} bytes"),
            Ok(n) => read += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => panic!("read header failed: {err}"),
        }
    }
    let header = FrameHeader::decode(&hdr_buf).expect("decode FrameHeader");
    let total = FrameHeader::WIRE_LEN + header.payload_len as usize;
    let mut full = vec![0u8; total];
    full[..FrameHeader::WIRE_LEN].copy_from_slice(&hdr_buf);
    reader
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read payload");
    Some(WardenControlMessage::decode_frame(&full).expect("decode_frame"))
}

fn sh_exec(script: &str, timeout_ms: u64) -> WardenExec {
    WardenExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms,
    }
}

fn exited(exit_code: i32, stdout: &[u8], stderr: &[u8]) -> WardenExecResult {
    WardenExecResult::Exited {
        exit_code,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    }
}

fn assert_failed_code(res: WardenExecResult, expected: i32) {
    assert!(
        matches!(res, WardenExecResult::Failed { code, .. } if code == expected),
        "expected Failed({expected}), got {res:?}"
    );
}

fn make_fifo(path: &Path) {
    let status = ChildGuard::new(
        Command::new("/bin/sh")
            .args(["-c", "mkfifo \"$1\"", "--"])
            .arg(path)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn mkfifo"),
    )
    .wait();
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

fn release_fifo(path: &Path) {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open fifo for write");
    let _ = f.write_all(b"\n");
}

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && !content.is_empty()
        {
            return content;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("file {} did not appear within {timeout:?}", path.display());
}

fn parse_pid(raw: &str) -> Pid {
    let n: i32 = raw.trim().parse().expect("numeric pid");
    Pid::from_raw(n).expect("positive pid")
}

fn assert_pid_gone(pid: Pid, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match test_kill_process(pid) {
            Err(Errno::SRCH) => return,
            Ok(()) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(()) => panic!(
                "process {} still alive after {timeout:?}",
                pid.as_raw_nonzero()
            ),
            Err(err) => panic!("test_kill_process({}) failed: {err}", pid.as_raw_nonzero()),
        }
    }
}

fn assert_pid_reaped_now(pid: Pid) {
    match test_kill_process(pid) {
        Err(Errno::SRCH) => {}
        Ok(()) => panic!(
            "direct child {} was not reaped before reply",
            pid.as_raw_nonzero()
        ),
        Err(err) => panic!("test_kill_process({}) failed: {err}", pid.as_raw_nonzero()),
    }
}

/// Script fragment that launches a detached descendant in a new process group holding
/// stdout and stderr open, writes its PID atomically to `daemon_pid`, signals `ready_fifo`,
/// and then blocks forever on `hold_fifo`.
fn detached_descendant_cmd(daemon_pid: &Path, ready_fifo: &Path, hold_fifo: &Path) -> String {
    let inner =
        r#"printf "%s\n" "$$" > "$1.tmp" && mv "$1.tmp" "$1"; printf "\n" > "$2"; read _ < "$3""#;
    format!(
        "if command -v setsid >/dev/null 2>&1; then \
            setsid /bin/sh -c '{inner}' -- '{pid}' '{ready}' '{hold}' & \
         else \
            set -m; /bin/sh -c '{inner}' -- '{pid}' '{ready}' '{hold}' & \
         fi; \
         read _ < '{ready}'",
        pid = daemon_pid.display(),
        ready = ready_fifo.display(),
        hold = hold_fifo.display(),
    )
}

#[test]
fn max_concurrent_execs_zero_is_rejected() {
    let cfg = AgentConfig {
        max_concurrent_execs: 0,
        ..AgentConfig::default()
    };
    let res = serve(Cursor::new(Vec::new()), Vec::new(), cfg);
    assert!(
        matches!(res, Err(AgentError::InvalidConfig(_))),
        "expected InvalidConfig, got {res:?}"
    );
}

#[test]
fn hello_negotiation_second_hello_and_unsupported_messages() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);
    assert_eq!(ver, PROTOCOL_VERSION);

    // Second Hello re-negotiates as the warden does and keeps the session open.
    assert_eq!(session.handshake(2), PROTOCOL_VERSION);

    // Unsupported version ranges return UNEXPECTED_MESSAGE and keep the session open.
    for (corr, (min_v, max_v)) in [(3, (1, 2)), (4, (99, 100)), (5, (3, 2))] {
        send_default_frame(
            session.client(),
            corr,
            &WardenControlMessage::Hello {
                min_protocol_version: min_v,
                max_protocol_version: max_v,
            },
        );
        assert_eq!(
            session.recv_error_code(corr),
            CONTROL_ERR_UNEXPECTED_MESSAGE
        );
    }

    // Known message not supported by the Vivid agent gets UNEXPECTED_MESSAGE and keeps open.
    session.send(ver, 6, &WardenControlMessage::QueryStatus);
    assert_eq!(session.recv_error_code(6), CONTROL_ERR_UNEXPECTED_MESSAGE);

    // Unknown msg_type with intact frame boundaries gets MALFORMED_FRAME (matching warden) and keeps open.
    let mut raw = FrameHeader {
        version: ver,
        msg_type: 999,
        payload_len: 3,
        correlation_id: 7,
    }
    .encode()
    .to_vec();
    raw.extend_from_slice(&[1, 2, 3]);
    session.send_raw(&raw);
    assert_eq!(session.recv_error_code(7), CONTROL_ERR_MALFORMED_FRAME);

    // Session is still healthy after all of the above.
    assert_eq!(
        session.exec(ver, 8, sh_exec("printf ok", LONG_TIMEOUT_MS)),
        exited(0, b"ok", b"")
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn messages_before_hello_match_warden() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());

    // Unsupported control message before Hello returns UNEXPECTED_MESSAGE and keeps open.
    send_default_frame(session.client(), 10, &WardenControlMessage::QueryStatus);
    assert_eq!(session.recv_error_code(10), CONTROL_ERR_UNEXPECTED_MESSAGE);

    // Valid v3 Exec before Hello runs and keeps session open, matching warden where Hello is optional.
    assert_eq!(
        session.exec(
            PROTOCOL_VERSION,
            11,
            sh_exec("printf pre-hello", LONG_TIMEOUT_MS),
        ),
        exited(0, b"pre-hello", b"")
    );

    // Hello after prior messages still negotiates cleanly.
    assert_eq!(session.handshake(12), PROTOCOL_VERSION);
    assert!(session.close_and_join().is_ok());
}

#[test]
fn invalid_exec_payload_replies_and_keeps_session_open() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Exec with argc == 0 (fails WardenExec::decode with InvalidField).
    let empty_argv_payload = [0u8, 0u8];
    let mut raw1 = FrameHeader {
        version: ver,
        msg_type: 115,
        payload_len: empty_argv_payload.len() as u32,
        correlation_id: 20,
    }
    .encode()
    .to_vec();
    raw1.extend_from_slice(&empty_argv_payload);
    session.send_raw(&raw1);
    assert_eq!(session.recv_error_code(20), CONTROL_ERR_MALFORMED_FRAME);

    // 2. Valid Exec bytes plus trailing garbage bytes (fails decode with TrailingBytes).
    let mut valid_frame = WardenControlMessage::Exec(sh_exec("true", LONG_TIMEOUT_MS))
        .encode_frame_with_version(ver, 21)
        .unwrap();
    let orig_len = u32::from_le_bytes(valid_frame[8..12].try_into().unwrap());
    valid_frame[8..12].copy_from_slice(&(orig_len + 2).to_le_bytes());
    valid_frame.extend_from_slice(&[0xAA, 0xBB]);
    session.send_raw(&valid_frame);
    assert_eq!(session.recv_error_code(21), CONTROL_ERR_MALFORMED_FRAME);

    // 3. Exec with timeout_ms == 0 or timeout_ms > MAX_EXEC_TIMEOUT_MS (fails WardenExec::decode).
    for (corr, bad_timeout) in [(22u64, 0u64), (23u64, MAX_EXEC_TIMEOUT_MS + 1)] {
        let mut frame = WardenControlMessage::Exec(sh_exec("true", LONG_TIMEOUT_MS))
            .encode_frame_with_version(ver, corr)
            .unwrap();
        let start = frame.len() - 8;
        frame[start..].copy_from_slice(&bad_timeout.to_le_bytes());
        session.send_raw(&frame);
        assert_eq!(session.recv_error_code(corr), CONTROL_ERR_MALFORMED_FRAME);
    }

    // 4. Valid Exec on the same session succeeds.
    assert_eq!(
        session.exec(ver, 24, sh_exec("printf recovered", LONG_TIMEOUT_MS)),
        exited(0, b"recovered", b"")
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn exec_framed_below_the_protocol_version_is_refused_and_closes() {
    let mut session = AgentSession::start(AgentConfig::default());
    session.handshake(1);

    // No version below `PROTOCOL_VERSION` exists any more: an Exec header at the previous one
    // is refused before a payload is read, so framing is lost and the session ends.
    session.send_raw(
        &FrameHeader {
            version: PROTOCOL_VERSION - 1,
            msg_type: 115,
            payload_len: 0,
            correlation_id: 40,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(40), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();
}

#[test]
fn oversized_frame_replies_payload_too_large_and_closes() {
    // 1. Exceeds configured max_frame_payload_len.
    let cfg = AgentConfig {
        max_frame_payload_len: 64,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(30);
    session.send_raw(
        &FrameHeader {
            version: ver,
            msg_type: 115,
            payload_len: 128,
            correlation_id: 31,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(31), CONTROL_ERR_PAYLOAD_TOO_LARGE);
    session.expect_eof_and_malformed();

    // 2. Exceeds protocol MAX_FRAME_PAYLOAD_LEN (u32::MAX), rejected without allocating.
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(32);
    session.send_raw(
        &FrameHeader {
            version: ver,
            msg_type: 115,
            payload_len: u32::MAX,
            correlation_id: 33,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(33), CONTROL_ERR_PAYLOAD_TOO_LARGE);
    session.expect_eof_and_malformed();
}

#[test]
fn stream_ending_mid_frame_and_bad_headers() {
    // 1. Bad magic bytes -> MALFORMED_FRAME (corr_id 0) and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.send_raw(&[0u8; FrameHeader::WIRE_LEN]);
    assert_eq!(session.recv_error_code(0), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 2. Unsupported header version -> MALFORMED_FRAME preserving corr_id and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.send_raw(
        &FrameHeader {
            version: PROTOCOL_VERSION + 42,
            msg_type: 104,
            payload_len: 0,
            correlation_id: 55,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(55), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 3. Stream ends mid-header -> MALFORMED_FRAME (corr_id 0) and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.client().write_all(b"RVSP\x02\x00\x64").unwrap();
    session.client().shutdown(Shutdown::Write).unwrap();
    assert_eq!(session.recv_error_code(0), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 4. Stream ends mid-payload -> MALFORMED_FRAME preserving corr_id and close.
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(60);
    let hdr = FrameHeader {
        version: ver,
        msg_type: 115,
        payload_len: 16,
        correlation_id: 61,
    };
    session.client().write_all(&hdr.encode()).unwrap();
    session.client().write_all(&[1, 2, 3, 4]).unwrap();
    session.client().shutdown(Shutdown::Write).unwrap();
    assert_eq!(session.recv_error_code(61), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();
}

#[test]
fn separate_stdout_stderr_exit_signal_devnull_stdin_and_default_timeout() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Separate stdout, stderr, and non-zero exit code.
    assert_eq!(
        session.exec(
            ver,
            7,
            sh_exec("printf out; printf err >&2; exit 23", LONG_TIMEOUT_MS),
        ),
        exited(23, b"out", b"err")
    );

    // 2. Exit by signal returns 128 + signo (SIGKILL = 9 -> 137).
    assert_eq!(
        session.exec(ver, 8, sh_exec("kill -9 $$", LONG_TIMEOUT_MS)),
        exited(128 + 9, b"", b"")
    );

    // 3. Stdin is /dev/null (reading stdin gets immediate EOF without blocking).
    assert_eq!(
        session.exec(
            ver,
            9,
            sh_exec(
                "cat; if read _; then printf data; else printf eof; fi",
                LONG_TIMEOUT_MS,
            ),
        ),
        exited(0, b"eof", b"")
    );

    // 4. Explicit DEFAULT_EXEC_TIMEOUT_MS from rvisor_protocol succeeds.
    assert_eq!(
        session.exec(
            ver,
            10,
            sh_exec("printf default-timeout", DEFAULT_EXEC_TIMEOUT_MS),
        ),
        exited(0, b"default-timeout", b"")
    );

    assert!(session.close_and_join().is_ok());
}

#[test]
fn workdir_env_overrides_and_failure_codes() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("env-wd");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).unwrap();
    let regular_file = tmp.path().join("not-a-dir");
    fs::write(&regular_file, b"hello").unwrap();
    let non_exec = tmp.path().join("no-exec");
    fs::write(&non_exec, b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    let bad_elf = tmp.path().join("bad-elf");
    fs::write(&bad_elf, b"\x7fBAD_EXECUTABLE").unwrap();
    fs::set_permissions(&bad_elf, fs::Permissions::from_mode(0o755)).unwrap();
    let custom_bin = tmp.path().join("custom-bin");
    fs::create_dir_all(&custom_bin).unwrap();
    let custom_tool = custom_bin.join("vivid-test-tool");
    fs::write(&custom_tool, b"#!/bin/sh\nprintf custom-path-ok\n").unwrap();
    fs::set_permissions(&custom_tool, fs::Permissions::from_mode(0o755)).unwrap();

    let mut default_env = BTreeMap::new();
    default_env.insert("BASE".into(), "from-config".into());
    default_env.insert("OVERRIDE".into(), "old".into());
    let cfg = AgentConfig {
        default_env,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(1);

    // Workdir, default env, request env override, and default PATH all apply.
    let canonical_wd = fs::canonicalize(&workdir).unwrap();
    let expected = format!("from-config|new|space $ ;|{}", canonical_wd.display());
    assert_eq!(
        session.exec(
            ver,
            2,
            WardenExec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '%s|%s|%s|%s' "$BASE" "$OVERRIDE" "$EXTRA" "$(pwd -P)""#.into(),
                ],
                env: vec![
                    ("OVERRIDE".into(), "new".into()),
                    ("EXTRA".into(), "space $ ;".into()),
                ],
                workdir: Some(workdir.to_str().unwrap().to_owned()),
                timeout_ms: LONG_TIMEOUT_MS,
            },
        ),
        exited(0, expected.as_bytes(), b"")
    );

    // Missing workdir (-ENOENT), non-directory workdir (-ENOTDIR), missing program (-ENOENT),
    // non-executable (-EACCES), bad executable format (-ENOEXEC).
    let cases = [
        (
            3,
            WardenExec {
                workdir: Some(tmp.path().join("does-not-exist").to_str().unwrap().into()),
                ..sh_exec("true", LONG_TIMEOUT_MS)
            },
            -2,
        ),
        (
            4,
            WardenExec {
                workdir: Some(regular_file.to_str().unwrap().into()),
                ..sh_exec("true", LONG_TIMEOUT_MS)
            },
            -20,
        ),
        (
            5,
            WardenExec {
                argv: vec![tmp.path().join("no-such-binary").to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -2,
        ),
        (
            6,
            WardenExec {
                argv: vec![non_exec.to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -13,
        ),
        (
            7,
            WardenExec {
                argv: vec![bad_elf.to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -8,
        ),
    ];
    for (corr, req, code) in cases {
        assert_failed_code(session.exec(ver, corr, req), code);
    }

    // Request PATH override resolves executables from the overridden PATH.
    assert_eq!(
        session.exec(
            ver,
            8,
            WardenExec {
                argv: vec!["vivid-test-tool".into()],
                env: vec![("PATH".into(), custom_bin.to_str().unwrap().into())],
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
        ),
        exited(0, b"custom-path-ok", b"")
    );

    assert!(session.close_and_join().is_ok());
}

#[test]
fn timeout_kills_command_and_all_descendants() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("timeout-pg");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "(read _ < '{fifo}') & p1=$!; \
         (read _ < '{fifo}') & p2=$!; \
         printf '%s\\n%s\\n%s\\n' \"$$\" \"$p1\" \"$p2\" > '{tmp}' && mv '{tmp}' '{pid}'; \
         wait",
        fifo = hold_fifo.display(),
        tmp = pid_tmp.display(),
        pid = pid_file.display(),
    );
    assert_failed_code(
        session.exec(ver, 11, sh_exec(&script, SHORT_TIMEOUT_MS)),
        -110,
    );

    let content = fs::read_to_string(&pid_file).expect("recorded pid file should exist");
    let pids: Vec<Pid> = content.lines().map(parse_pid).collect();
    assert_eq!(
        pids.len(),
        3,
        "expected shell + two child pids: {content:?}"
    );
    let mut guards = PidGuard::new();
    for &pid in &pids[1..] {
        guards.track(pid);
    }
    assert_pid_reaped_now(pids[0]);
    for &pid in &pids[1..] {
        assert_pid_gone(pid, WAIT_DEADLINE);
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn daemonised_descendant_holding_pipes_timeout_and_normal_exit() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("daemon-pipes");
    let mut guards = PidGuard::new();

    // Case 1: Normal exit while a descendant in a different process group holds both pipes open.
    {
        let daemon_pid_file = tmp.path().join("norm-daemon.pid");
        let parent_pid_file = tmp.path().join("norm-parent.pid");
        let ready_fifo = tmp.path().join("norm-ready.fifo");
        let hold_fifo = tmp.path().join("norm-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&hold_fifo);

        let cfg = AgentConfig {
            max_concurrent_execs: 1,
            ..AgentConfig::default()
        };
        let mut session = AgentSession::start(cfg);
        let ver = session.handshake(1);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &hold_fifo);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             printf parent-out; printf parent-err >&2; \
             {detach}; exit 42",
            ppid = parent_pid_file.display(),
        );
        session.send(
            ver,
            2,
            &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );
        // Track daemon PID before waiting for the reply so it is cleaned up if the test fails.
        let daemon_pid = parse_pid(&wait_for_file(&daemon_pid_file, WAIT_DEADLINE));
        guards.track(daemon_pid);

        assert_eq!(
            session.recv_exec(2),
            exited(42, b"parent-out", b"parent-err")
        );

        let parent_pid = parse_pid(&fs::read_to_string(&parent_pid_file).unwrap());
        assert_ne!(daemon_pid, parent_pid);
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive holding pipes"
        );
        assert_ne!(
            getpgid(Some(daemon_pid)).ok(),
            Some(parent_pid),
            "daemonised descendant must have left the parent's process group"
        );

        // Concurrency slot (limit 1) must be free immediately.
        assert_eq!(
            session.exec(ver, 3, sh_exec("printf slot-free", LONG_TIMEOUT_MS)),
            exited(0, b"slot-free", b"")
        );

        // serve must return cleanly when peer closes even while daemon holds pipes.
        assert!(session.close_and_join().is_ok());

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }

    // Case 2: Timeout while a descendant in a different process group holds both pipes open.
    {
        let daemon_pid_file = tmp.path().join("to-daemon.pid");
        let parent_pid_file = tmp.path().join("to-parent.pid");
        let ready_fifo = tmp.path().join("to-ready.fifo");
        let daemon_hold = tmp.path().join("to-daemon-hold.fifo");
        let parent_hold = tmp.path().join("to-parent-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&daemon_hold);
        make_fifo(&parent_hold);

        let cfg = AgentConfig {
            max_concurrent_execs: 1,
            ..AgentConfig::default()
        };
        let mut session = AgentSession::start(cfg);
        let ver = session.handshake(10);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &daemon_hold);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             {detach}; \
             read _ < '{phold}'",
            ppid = parent_pid_file.display(),
            phold = parent_hold.display(),
        );
        session.send(
            ver,
            11,
            &WardenControlMessage::Exec(sh_exec(&script, SHORT_TIMEOUT_MS)),
        );
        // Track daemon PID before waiting for the timeout reply.
        let daemon_pid = parse_pid(&wait_for_file(&daemon_pid_file, WAIT_DEADLINE));
        guards.track(daemon_pid);

        assert_failed_code(session.recv_exec(11), -110);

        let parent_pid = parse_pid(&fs::read_to_string(&parent_pid_file).unwrap());
        assert_ne!(daemon_pid, parent_pid);
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive after parent timeout"
        );
        assert_ne!(
            getpgid(Some(daemon_pid)).ok(),
            Some(parent_pid),
            "daemonised descendant must have left the parent's process group"
        );

        // Concurrency slot (limit 1) must be free immediately.
        assert_eq!(
            session.exec(ver, 12, sh_exec("printf slot-free-2", LONG_TIMEOUT_MS)),
            exited(0, b"slot-free-2", b"")
        );

        // serve must return cleanly when peer closes even while daemon holds pipes.
        assert!(session.close_and_join().is_ok());

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }

    // Case 3: Session shutdown while an active exec has a detached descendant holding both pipes open.
    {
        let daemon_pid_file = tmp.path().join("sd-daemon.pid");
        let parent_pid_file = tmp.path().join("sd-parent.pid");
        let ready_fifo = tmp.path().join("sd-ready.fifo");
        let daemon_hold = tmp.path().join("sd-daemon-hold.fifo");
        let parent_hold = tmp.path().join("sd-parent-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&daemon_hold);
        make_fifo(&parent_hold);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(20);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &daemon_hold);
        let script = format!(
            "{detach}; \
             printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             read _ < '{phold}'",
            ppid = parent_pid_file.display(),
            phold = parent_hold.display(),
        );
        session.send(
            ver,
            21,
            &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );

        let parent_pid = parse_pid(&wait_for_file(&parent_pid_file, WAIT_DEADLINE));
        let daemon_pid = parse_pid(&fs::read_to_string(&daemon_pid_file).unwrap());
        guards.track(daemon_pid);
        assert_ne!(daemon_pid, parent_pid);
        assert_ne!(getpgid(Some(daemon_pid)).ok(), Some(parent_pid));

        assert!(session.close_and_join().is_ok());
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive after session shutdown"
        );

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }
}

#[test]
fn post_exit_drain_returns_all_buffered_output_over_50_runs() {
    if !require_sh() {
        return;
    }

    const ITERATIONS: usize = 60;
    let tmp = TempDir::new("post-exit-drain");
    let expected_stdout: Vec<u8> = (0..(80 * 1024 + 37))
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    let expected_stderr: Vec<u8> = (0..(48 * 1024 + 19))
        .map(|i| ((i * 37 + 91) % 251) as u8)
        .collect();
    let stdout_file = tmp.path().join("stdout.bin");
    let stderr_file = tmp.path().join("stderr.bin");
    fs::write(&stdout_file, &expected_stdout).unwrap();
    fs::write(&stderr_file, &expected_stderr).unwrap();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    for i in 0..ITERATIONS {
        let req = WardenExec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "cat \"$1\"; exec cat \"$2\" >&2".into(),
                "--".into(),
                stdout_file.to_str().unwrap().into(),
                stderr_file.to_str().unwrap().into(),
            ],
            env: Vec::new(),
            workdir: None,
            timeout_ms: LONG_TIMEOUT_MS,
        };
        match session.exec(ver, 100 + i as u64, req) {
            WardenExecResult::Exited {
                exit_code,
                stdout,
                stderr,
            } => {
                assert_eq!(exit_code, 0, "iteration {i}: unexpected exit_code");
                assert_eq!(
                    stdout.len(),
                    expected_stdout.len(),
                    "iteration {i}: stdout truncated ({} != {})",
                    stdout.len(),
                    expected_stdout.len()
                );
                assert_eq!(
                    stderr.len(),
                    expected_stderr.len(),
                    "iteration {i}: stderr truncated ({} != {})",
                    stderr.len(),
                    expected_stderr.len()
                );
                assert_eq!(stdout, expected_stdout, "iteration {i}: stdout mismatch");
                assert_eq!(stderr, expected_stderr, "iteration {i}: stderr mismatch");
            }
            other => panic!("iteration {i}: expected Exited, got {other:?}"),
        }
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn normal_exit_long_after_closing_both_pipes() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("close-pipes-then-exit");
    let pid_file = tmp.path().join("child.pid");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);
    let mut guards = PidGuard::new();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "exec >&- 2>&-; \
         printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         read _ < '{fifo}'; \
         exit 3",
        pid = pid_file.display(),
        fifo = hold_fifo.display(),
    );
    session.send(
        ver,
        2,
        &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );

    let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
    guards.track(child_pid);

    // Wait longer than POST_EXIT_DRAIN so both pipes hit EOF long before exit.
    thread::sleep(Duration::from_millis(100));
    assert!(
        test_kill_process(child_pid).is_ok(),
        "child should still be blocked on FIFO after closing both pipes"
    );

    release_fifo(&hold_fifo);
    assert_eq!(session.recv_exec(2), exited(3, b"", b""));
    assert_pid_reaped_now(child_pid);

    assert!(session.close_and_join().is_ok());
}

#[test]
fn output_cap_simultaneous_1mib_and_over_limit_reaps_child() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("output-cap");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Exactly 1 MiB on stdout AND 1 MiB on stderr simultaneously succeeds.
    match session.exec(
        ver,
        1,
        sh_exec(
            "(dd if=/dev/zero bs=1024 count=1024 2>/dev/null) & \
             (dd if=/dev/zero bs=1024 count=1024 >&2 2>/dev/null) & \
             wait",
            LONG_TIMEOUT_MS,
        ),
    ) {
        WardenExecResult::Exited {
            exit_code: 0,
            stdout,
            stderr,
        } => {
            assert_eq!(stdout.len(), MAX_EXEC_OUTPUT_BYTES);
            assert_eq!(stderr.len(), MAX_EXEC_OUTPUT_BYTES);
        }
        other => panic!("expected Exited with 1 MiB stdout+stderr, got {other:?}"),
    }

    // 2. Over 1 MiB on stdout returns -E2BIG (-7) and reaps the child (checked via kill -0).
    let out_pid_file = tmp.path().join("over-out.pid");
    let out_script = format!(
        "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         dd if=/dev/zero bs=1024 count=1024 2>/dev/null; \
         printf x; \
         read _ < '{fifo}'",
        pid = out_pid_file.display(),
        fifo = hold_fifo.display(),
    );
    assert_failed_code(
        session.exec(ver, 2, sh_exec(&out_script, LONG_TIMEOUT_MS)),
        -7,
    );
    assert_pid_reaped_now(parse_pid(
        &fs::read_to_string(&out_pid_file).expect("stdout overflow pid"),
    ));

    // 3. Over 1 MiB on stderr returns -E2BIG (-7) and reaps the child (checked via kill -0).
    let err_pid_file = tmp.path().join("over-err.pid");
    let err_script = format!(
        "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         dd if=/dev/zero bs=1024 count=1024 >&2 2>/dev/null; \
         printf x >&2; \
         read _ < '{fifo}'",
        pid = err_pid_file.display(),
        fifo = hold_fifo.display(),
    );
    assert_failed_code(
        session.exec(ver, 3, sh_exec(&err_script, LONG_TIMEOUT_MS)),
        -7,
    );
    assert_pid_reaped_now(parse_pid(
        &fs::read_to_string(&err_pid_file).expect("stderr overflow pid"),
    ));

    assert!(session.close_and_join().is_ok());
}

#[test]
fn concurrency_limit_and_out_of_order_correlation_ids() {
    if !require_sh() {
        return;
    }

    const LIMIT: usize = 3;
    let tmp = TempDir::new("concurrency");
    let gates: Vec<PathBuf> = (1..=LIMIT)
        .map(|i| {
            let p = tmp.path().join(format!("gate-{i}.fifo"));
            make_fifo(&p);
            p
        })
        .collect();
    let readies: Vec<PathBuf> = (1..=LIMIT)
        .map(|i| tmp.path().join(format!("ready-{i}")))
        .collect();

    let cfg = AgentConfig {
        max_concurrent_execs: LIMIT,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(1);

    let labels = ["first", "second", "third"];
    for i in 0..LIMIT {
        let script = format!(
            "printf ok > '{r}.tmp' && mv '{r}.tmp' '{r}'; read _ < '{g}'; printf '{l}'",
            r = readies[i].display(),
            g = gates[i].display(),
            l = labels[i],
        );
        session.send(
            ver,
            101 + i as u64,
            &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );
    }

    for ready in &readies {
        wait_for_file(ready, WAIT_DEADLINE);
    }

    // All LIMIT slots are occupied: a 4th exec immediately fails with -EBUSY (-16).
    assert_failed_code(
        session.exec(ver, 104, sh_exec("printf busy", LONG_TIMEOUT_MS)),
        -16,
    );

    // Unblock in reverse order (103, 102, 101) and verify exact out-of-order delivery.
    for (idx, expected_corr, expected_out) in [
        (2usize, 103u64, b"third".as_slice()),
        (1usize, 102u64, b"second".as_slice()),
        (0usize, 101u64, b"first".as_slice()),
    ] {
        release_fifo(&gates[idx]);
        assert_eq!(
            session.recv_exec(expected_corr),
            exited(0, expected_out, b"")
        );
    }

    // Slots are released once commands finish.
    assert_eq!(
        session.exec(ver, 105, sh_exec("printf after", LONG_TIMEOUT_MS)),
        exited(0, b"after", b"")
    );

    assert!(session.close_and_join().is_ok());
}

#[test]
fn session_close_kills_and_reaps_running_command() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("session-close");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "(read _ < '{fifo}') & p1=$!; \
         printf '%s\\n%s\\n' \"$$\" \"$p1\" > '{tmp}' && mv '{tmp}' '{pid}'; \
         wait",
        fifo = hold_fifo.display(),
        tmp = pid_tmp.display(),
        pid = pid_file.display(),
    );
    session.send(
        ver,
        42,
        &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );

    let content = wait_for_file(&pid_file, WAIT_DEADLINE);
    let pids: Vec<Pid> = content.lines().map(parse_pid).collect();
    assert_eq!(pids.len(), 2, "expected shell and child pids: {content:?}");

    let res = session.close_and_join();
    assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");

    assert_pid_reaped_now(pids[0]);
    assert_pid_gone(pids[1], WAIT_DEADLINE);
}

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

#[test]
fn binary_stdio_roundtrip_and_version_flag() {
    if !require_sh() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_rvisor-vivid-agent");

    for flag in ["-V", "--version"] {
        let out = Command::new(bin).arg(flag).output().expect("run version");
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("rvisor-vivid-agent {BINARY_VERSION_TAG}\n")
        );
    }

    let mut child = ChildGuard::new(
        Command::new(bin)
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-vivid-agent --stdio"),
    );

    let mut stdin = child.inner_mut().stdin.take().expect("stdin");
    let mut stdout = child.inner_mut().stdout.take().expect("stdout");

    send_default_frame(
        &mut stdin,
        1,
        &WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    let (hdr, msg) = recv_frame(&mut stdout).expect("HelloAck from binary");
    assert_eq!(hdr.correlation_id, 1);
    let ver = match msg {
        WardenControlMessage::HelloAck {
            negotiated_protocol_version,
        } => negotiated_protocol_version,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    assert_eq!(ver, PROTOCOL_VERSION);

    // Sent before the introduction is read, so a binary that sends none fails the next
    // assertion with this answer instead of leaving the pipe read waiting.
    send_frame(
        &mut stdin,
        ver,
        2,
        &WardenControlMessage::Exec(sh_exec("printf hello-vivid; exit 5", LONG_TIMEOUT_MS)),
    );
    let (hdr, msg) = recv_frame(&mut stdout).expect("AgentInfo from binary");
    assert_eq!((hdr.correlation_id, msg), (0, agent_info()));
    let (hdr, msg) = recv_frame(&mut stdout).expect("ExecResult from binary");
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(exited(5, b"hello-vivid", b""))
    );

    drop(stdin);
    let mut rest = Vec::new();
    let _ = stdout.read_to_end(&mut rest);
    assert!(rest.is_empty(), "unexpected trailing bytes: {rest:?}");

    let status = child.wait();
    assert!(status.success(), "expected exit 0, got {status:?}");
}

#[test]
fn binary_usage_errors_exit_nonzero_one_line() {
    let bin = env!("CARGO_BIN_EXE_rvisor-vivid-agent");

    for args in [
        &[][..],
        &["--unknown-flag"][..],
        &["--stdio", "--extra"][..],
    ] {
        let out = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run binary with bad args");
        assert!(
            !out.status.success(),
            "args {args:?} should exit non-zero, got {:?}",
            out.status
        );
        assert!(
            out.stdout.is_empty(),
            "args {args:?} wrote to stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8(out.stderr).expect("utf-8 stderr");
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "args {args:?} expected one-line error on stderr, got: {stderr:?}"
        );
        assert!(
            lines[0].contains("--stdio"),
            "args {args:?} stderr should mention --stdio: {stderr:?}"
        );
    }
}

fn find_thread_tid_by_comm(expected_comm: &str, timeout: Duration) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    loop {
        for entry in fs::read_dir("/proc/self/task")? {
            let Ok(entry) = entry else { continue };
            if let Ok(comm) = fs::read_to_string(entry.path().join("comm"))
                && comm.trim_end_matches('\n') == expected_comm
            {
                return Ok(Some(entry.file_name().to_string_lossy().into_owned()));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn read_voluntary_ctxt_switches(tid: &str) -> io::Result<Option<u64>> {
    let status = fs::read_to_string(format!("/proc/self/task/{tid}/status"))?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            let count = rest.trim().parse::<u64>().map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("parse voluntary_ctxt_switches `{rest}`: {err}"),
                )
            })?;
            return Ok(Some(count));
        }
    }
    Ok(None)
}

#[test]
fn idle_exec_has_no_periodic_wakeups() {
    if !require_sh() {
        return;
    }
    if let Err(err) = fs::read_dir("/proc/self/task") {
        eprintln!("skipping test: /proc/self/task is not readable: {err}");
        return;
    }

    const CORR_ID: u64 = 4242;
    const THREAD_COMM: &str = "vivid-exec-4242";
    const SAMPLE_WINDOW: Duration = Duration::from_millis(1_200);
    const MAX_SWITCHES: u64 = 20;

    let tmp = TempDir::new("idle-wakeups");
    let hold_fifo = tmp.path().join("hold.fifo");
    let ready_file = tmp.path().join("ready");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "printf ok > '{r}.tmp' && mv '{r}.tmp' '{r}'; read _ < '{fifo}'; printf done",
        r = ready_file.display(),
        fifo = hold_fifo.display(),
    );
    session.send(
        ver,
        CORR_ID,
        &WardenControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );
    wait_for_file(&ready_file, WAIT_DEADLINE);

    // Let the exec thread settle into poll before sampling.
    thread::sleep(Duration::from_millis(50));

    let tid = match find_thread_tid_by_comm(THREAD_COMM, WAIT_DEADLINE) {
        Ok(Some(tid)) => tid,
        Ok(None) => panic!("exec thread `{THREAD_COMM}` not found under /proc/self/task"),
        Err(err) => {
            release_fifo(&hold_fifo);
            let _ = recv_frame(session.client());
            let _ = session.close_and_join();
            eprintln!("skipping test: could not read /proc/self/task: {err}");
            return;
        }
    };

    let before = match read_voluntary_ctxt_switches(&tid) {
        Ok(Some(v)) => v,
        Ok(None) => {
            release_fifo(&hold_fifo);
            let _ = recv_frame(session.client());
            let _ = session.close_and_join();
            eprintln!(
                "skipping test: voluntary_ctxt_switches missing in /proc/self/task/{tid}/status"
            );
            return;
        }
        Err(err) => panic!("failed reading /proc/self/task/{tid}/status before sleep: {err}"),
    };

    thread::sleep(SAMPLE_WINDOW);

    let after = read_voluntary_ctxt_switches(&tid)
        .expect("read /proc/self/task/<tid>/status after sleep")
        .expect("voluntary_ctxt_switches present after sleep");

    release_fifo(&hold_fifo);
    assert_eq!(session.recv_exec(CORR_ID), exited(0, b"done", b""));
    assert!(session.close_and_join().is_ok());

    let delta = after.saturating_sub(before);
    eprintln!(
        "idle_exec_has_no_periodic_wakeups: tid={tid} before={before} after={after} delta={delta} window={SAMPLE_WINDOW:?}"
    );
    assert!(
        delta < MAX_SWITCHES,
        "exec thread made {delta} voluntary context switches over {SAMPLE_WINDOW:?} \
         (before={before}, after={after}); expected < {MAX_SWITCHES}"
    );
}

#[test]
fn cancel_blocked_silent_child_without_timer() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("cancel-silent");
    let mut guards = PidGuard::new();

    // 1. Plain blocked, silent child with maximum timeout (1 hour).
    {
        let pid_file = tmp.path().join("plain.pid");
        let hold_fifo = tmp.path().join("plain-hold.fifo");
        make_fifo(&hold_fifo);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(1);

        let script = format!(
            "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; read _ < '{fifo}'",
            pid = pid_file.display(),
            fifo = hold_fifo.display(),
        );
        session.send(
            ver,
            2,
            &WardenControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
        guards.track(child_pid);

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "plain");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(child_pid);
    }

    // 2. Blocked, silent child that already closed stdout and stderr (only pidfd in poll set).
    {
        let pid_file = tmp.path().join("closed-pipes.pid");
        let hold_fifo = tmp.path().join("closed-pipes-hold.fifo");
        make_fifo(&hold_fifo);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(10);

        let script = format!(
            "exec >/dev/null 2>&1; \
             printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
             read _ < '{fifo}'",
            pid = pid_file.display(),
            fifo = hold_fifo.display(),
        );
        session.send(
            ver,
            11,
            &WardenControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
        guards.track(child_pid);
        thread::sleep(Duration::from_millis(50));

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "closed pipes");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(child_pid);
    }

    // 3. Blocked, silent child with a detached descendant holding pipes open (no pipe EOF on kill;
    // waking poll depends strictly on the child's pidfd, with a 1-hour exec timeout).
    {
        let daemon_pid_file = tmp.path().join("daemon.pid");
        let parent_pid_file = tmp.path().join("parent.pid");
        let ready_fifo = tmp.path().join("ready.fifo");
        let daemon_hold = tmp.path().join("daemon-hold.fifo");
        let parent_hold = tmp.path().join("parent-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&daemon_hold);
        make_fifo(&parent_hold);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(20);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &daemon_hold);
        let script = format!(
            "{detach}; \
             printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             read _ < '{phold}'",
            ppid = parent_pid_file.display(),
            phold = parent_hold.display(),
        );
        session.send(
            ver,
            21,
            &WardenControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let parent_pid = parse_pid(&wait_for_file(&parent_pid_file, WAIT_DEADLINE));
        let daemon_pid = parse_pid(&fs::read_to_string(&daemon_pid_file).unwrap());
        guards.track(parent_pid);
        guards.track(daemon_pid);

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "detached pipes");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive"
        );
        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }
}

#[test]
fn cancel_child_in_different_process_group() {
    // Re-exec helper mode: move this direct child into the target process group
    // (leaving its spawned pgid), publish our PID, and block on the FIFO until killed.
    if let Ok(target) = std::env::var("RVISOR_SETPGID_TARGET") {
        setpgid(None, Some(parse_pid(&target))).expect("setpgid");
        let pid_file = PathBuf::from(std::env::var("RVISOR_SETPGID_PID_FILE").unwrap());
        let tmp = pid_file.with_extension("tmp");
        fs::write(&tmp, format!("{}\n", std::process::id())).expect("write pid");
        fs::rename(&tmp, &pid_file).expect("rename pid");
        let _ = fs::File::open(std::env::var("RVISOR_SETPGID_FIFO").unwrap());
        return;
    }

    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("cancel-setpgid");
    let pid_file = tmp.path().join("child.pid");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);
    let mut guards = PidGuard::new();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let exe = std::env::current_exe().expect("current_exe");
    let target_pgid = getpgrp();
    let req = WardenExec {
        argv: vec![
            exe.to_str().unwrap().into(),
            "--exact".into(),
            "cancel_child_in_different_process_group".into(),
        ],
        env: vec![
            (
                "RVISOR_SETPGID_TARGET".into(),
                target_pgid.as_raw_nonzero().to_string(),
            ),
            (
                "RVISOR_SETPGID_PID_FILE".into(),
                pid_file.to_str().unwrap().into(),
            ),
            (
                "RVISOR_SETPGID_FIFO".into(),
                hold_fifo.to_str().unwrap().into(),
            ),
        ],
        workdir: None,
        timeout_ms: MAX_EXEC_TIMEOUT_MS,
    };
    session.send(ver, 2, &WardenControlMessage::Exec(req));

    let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
    guards.track(child_pid);
    assert_ne!(
        getpgid(Some(child_pid)).ok(),
        Some(child_pid),
        "direct child must have moved out of its spawned process group"
    );

    let res = session.close_and_join_timeout(CANCEL_DEADLINE, "setpgid child");
    assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
    assert_pid_reaped_now(child_pid);
}
