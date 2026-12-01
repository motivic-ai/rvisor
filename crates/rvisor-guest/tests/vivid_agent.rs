#![forbid(unsafe_code)]

//! Integration tests for the transport-neutral Vivid guest agent core and `rvisor-vivid-agent`.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::BINARY_VERSION_TAG;
use rvisor_guest::agent::{AgentConfig, AgentError, MAX_EXEC_TIMEOUT_MS, serve};
use rvisor_protocol::{
    EXEC_PROTOCOL_VERSION, FrameHeader, MAX_EXEC_OUTPUT_BYTES, MIN_SUPPORTED_PROTOCOL_VERSION,
    PROTOCOL_VERSION, WardenControlMessage, WardenExec, WardenExecResult,
};

const CONTROL_ERR_UNEXPECTED_MESSAGE: i32 = -3;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-agent-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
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

struct AgentSession {
    client: Option<UnixStream>,
    handle: Option<thread::JoinHandle<Result<(), AgentError>>>,
}

impl AgentSession {
    fn start(config: AgentConfig) -> Self {
        let (server, client) = UnixStream::pair().expect("UnixStream::pair");
        let server_writer = server.try_clone().expect("clone server stream");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set_read_timeout");
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set_write_timeout");
        let handle = thread::spawn(move || serve(server, server_writer, config));
        Self {
            client: Some(client),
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
        match msg {
            WardenControlMessage::HelloAck {
                negotiated_protocol_version,
            } => {
                assert_eq!(hdr.version, negotiated_protocol_version);
                assert!(negotiated_protocol_version >= EXEC_PROTOCOL_VERSION);
                negotiated_protocol_version
            }
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

    fn close_and_join(mut self) -> Result<(), AgentError> {
        drop(self.client.take());
        self.handle
            .take()
            .expect("session handle")
            .join()
            .expect("agent thread panicked")
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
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

fn sh_exec(script: &str, timeout_ms: Option<u64>) -> WardenExec {
    WardenExec {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms,
    }
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn assert_pid_gone(pid: u32, timeout: Duration) {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let stat_path = proc_dir.join("stat");
    let deadline = Instant::now() + timeout;
    loop {
        if !proc_dir.exists() {
            return;
        }
        // A freshly killed orphan may briefly appear as a zombie until PID 1 reaps it.
        if let Ok(stat) = fs::read_to_string(&stat_path)
            && let Some(after_comm) = stat.rsplit_once(')')
            && let Some(state) = after_comm.1.trim_start().chars().next()
            && state == 'Z'
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        if Instant::now() >= deadline {
            let state = fs::read_to_string(&stat_path).unwrap_or_else(|_| "<gone>".into());
            panic!("process {pid} still present in /proc after {timeout:?}: {state}");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn hello_negotiation_refusals_and_unsupported_messages() {
    // 1. Valid Hello negotiates, unsupported messages get Error and session continues.
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);
    assert_eq!(ver, PROTOCOL_VERSION);

    // Known message not supported by the Vivid agent gets Error and keeps session open.
    send_frame(session.client(), ver, 2, &WardenControlMessage::QueryStatus);
    let (hdr, msg) = recv_frame(session.client()).expect("error reply for QueryStatus");
    assert_eq!(hdr.correlation_id, 2);
    assert!(matches!(
        msg,
        WardenControlMessage::Error {
            code: CONTROL_ERR_UNEXPECTED_MESSAGE,
            ..
        }
    ));

    // Unknown msg_type with valid header framing gets Error and keeps session open.
    let unknown_hdr = FrameHeader {
        version: ver,
        msg_type: 999,
        payload_len: 3,
        correlation_id: 3,
    };
    let mut raw = unknown_hdr.encode().to_vec();
    raw.extend_from_slice(&[1, 2, 3]);
    session.client().write_all(&raw).unwrap();
    session.client().flush().unwrap();
    let (hdr, msg) = recv_frame(session.client()).expect("error reply for unknown msg_type");
    assert_eq!(hdr.correlation_id, 3);
    assert!(matches!(
        msg,
        WardenControlMessage::Error {
            code: CONTROL_ERR_UNEXPECTED_MESSAGE,
            ..
        }
    ));

    // Session is still healthy after unsupported/unknown messages.
    send_frame(
        session.client(),
        ver,
        4,
        &WardenControlMessage::Exec(sh_exec("printf ok", Some(5000))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("exec result after unsupported msg");
    assert_eq!(hdr.correlation_id, 4);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout: b"ok".to_vec(),
            stderr: Vec::new(),
        })
    );
    assert!(session.close_and_join().is_ok());

    // 2. Exec before Hello is refused with Error and closes session with Protocol error.
    let mut session = AgentSession::start(AgentConfig::default());
    send_frame(
        session.client(),
        EXEC_PROTOCOL_VERSION,
        10,
        &WardenControlMessage::Exec(sh_exec("printf nope", Some(5000))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("error reply for exec before hello");
    assert_eq!(hdr.correlation_id, 10);
    assert!(matches!(
        msg,
        WardenControlMessage::Error {
            code: CONTROL_ERR_UNEXPECTED_MESSAGE,
            ..
        }
    ));
    assert!(recv_frame(session.client()).is_none(), "expected EOF");
    assert!(matches!(
        session.close_and_join(),
        Err(AgentError::Protocol(_))
    ));

    // 3. Peer with version range that does not include EXEC_PROTOCOL_VERSION is refused.
    for (min_v, max_v) in [(1, 2), (99, 100), (3, 2)] {
        let mut session = AgentSession::start(AgentConfig::default());
        send_default_frame(
            session.client(),
            20,
            &WardenControlMessage::Hello {
                min_protocol_version: min_v,
                max_protocol_version: max_v,
            },
        );
        let (hdr, msg) = recv_frame(session.client()).expect("error reply for bad version");
        assert_eq!(hdr.correlation_id, 20);
        assert!(matches!(
            msg,
            WardenControlMessage::Error {
                code: CONTROL_ERR_UNEXPECTED_MESSAGE,
                ..
            }
        ));
        assert!(recv_frame(session.client()).is_none(), "expected EOF");
        assert!(matches!(
            session.close_and_join(),
            Err(AgentError::Protocol(_))
        ));
    }

    // 4. Malformed frame (bad magic) ends session with MalformedFrame.
    let mut session = AgentSession::start(AgentConfig::default());
    session.client().write_all(&[0u8; 20]).unwrap();
    session.client().flush().unwrap();
    assert!(recv_frame(session.client()).is_none());
    assert!(matches!(
        session.close_and_join(),
        Err(AgentError::MalformedFrame(_))
    ));

    // 5. Oversized payload ends session with MalformedFrame.
    let cfg = AgentConfig {
        max_frame_payload_len: 64,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(30);
    let big_hdr = FrameHeader {
        version: ver,
        msg_type: 115,
        payload_len: 128,
        correlation_id: 31,
    };
    session.client().write_all(&big_hdr.encode()).unwrap();
    session.client().flush().unwrap();
    assert!(recv_frame(session.client()).is_none());
    assert!(matches!(
        session.close_and_join(),
        Err(AgentError::MalformedFrame(_))
    ));
}

#[test]
fn separate_stdout_stderr_and_exit_code() {
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    send_frame(
        session.client(),
        ver,
        7,
        &WardenControlMessage::Exec(sh_exec("printf out; printf err >&2; exit 23", Some(5000))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("exec result");
    assert_eq!(hdr.correlation_id, 7);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 23,
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
        })
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn workdir_env_overrides_and_failure_codes() {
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
    let req = WardenExec {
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
        timeout_ms: Some(5000),
    };
    send_frame(session.client(), ver, 2, &WardenControlMessage::Exec(req));
    let (hdr, msg) = recv_frame(session.client()).unwrap();
    assert_eq!(hdr.correlation_id, 2);
    let canonical_wd = fs::canonicalize(&workdir).unwrap();
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout: format!("from-config|new|space $ ;|{}", canonical_wd.display()).into_bytes(),
            stderr: Vec::new(),
        })
    );

    // Missing workdir -> -ENOENT (-2), matching warden.
    let missing_wd = WardenExec {
        argv: vec!["sh".into(), "-c".into(), "true".into()],
        env: Vec::new(),
        workdir: Some(
            tmp.path()
                .join("does-not-exist")
                .to_str()
                .unwrap()
                .to_owned(),
        ),
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        3,
        &WardenControlMessage::Exec(missing_wd),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -2, .. })
        ),
        "expected -2 (ENOENT) for missing workdir, got {msg:?}"
    );

    // Non-directory workdir -> -ENOTDIR (-20), matching warden.
    let file_wd = WardenExec {
        argv: vec!["sh".into(), "-c".into(), "true".into()],
        env: Vec::new(),
        workdir: Some(regular_file.to_str().unwrap().to_owned()),
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        4,
        &WardenControlMessage::Exec(file_wd),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -20, .. })
        ),
        "expected -20 (ENOTDIR) for file workdir, got {msg:?}"
    );

    // Missing program -> -ENOENT (-2), matching warden.
    let missing_prog = WardenExec {
        argv: vec![
            tmp.path()
                .join("no-such-binary")
                .to_str()
                .unwrap()
                .to_owned(),
        ],
        env: Vec::new(),
        workdir: None,
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        5,
        &WardenControlMessage::Exec(missing_prog),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -2, .. })
        ),
        "expected -2 (ENOENT) for missing program, got {msg:?}"
    );

    // Non-executable program -> -EACCES (-13), matching warden.
    let perm_prog = WardenExec {
        argv: vec![non_exec.to_str().unwrap().to_owned()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        6,
        &WardenControlMessage::Exec(perm_prog),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -13, .. })
        ),
        "expected -13 (EACCES) for non-executable program, got {msg:?}"
    );

    // Invalid executable format -> -ENOEXEC (-8), matching warden.
    let bad_exec = WardenExec {
        argv: vec![bad_elf.to_str().unwrap().to_owned()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        7,
        &WardenControlMessage::Exec(bad_exec),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -8, .. })
        ),
        "expected -8 (ENOEXEC) for invalid executable, got {msg:?}"
    );

    // Request PATH override resolves executables from the overridden PATH.
    let path_override = WardenExec {
        argv: vec!["vivid-test-tool".into()],
        env: vec![("PATH".into(), custom_bin.to_str().unwrap().to_owned())],
        workdir: None,
        timeout_ms: Some(5000),
    };
    send_frame(
        session.client(),
        ver,
        8,
        &WardenControlMessage::Exec(path_override),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout: b"custom-path-ok".to_vec(),
            stderr: Vec::new(),
        })
    );

    // Timeout exceeding MAX_EXEC_TIMEOUT_MS -> -EINVAL (-22).
    let over_timeout = sh_exec("true", Some(MAX_EXEC_TIMEOUT_MS + 1));
    send_frame(
        session.client(),
        ver,
        9,
        &WardenControlMessage::Exec(over_timeout),
    );
    let (_, msg) = recv_frame(session.client()).unwrap();
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -22, .. })
        ),
        "expected -22 (EINVAL) for over-limit timeout, got {msg:?}"
    );

    assert!(session.close_and_join().is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn timeout_kills_command_and_all_descendants() {
    let tmp = TempDir::new("timeout-pg");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "sleep 30 & p1=$!; sleep 30 & p2=$!; printf '%s\\n%s\\n' \"$p1\" \"$p2\" > '{}' && mv '{}' '{}'; wait",
        pid_tmp.display(),
        pid_tmp.display(),
        pid_file.display()
    );
    let started = Instant::now();
    send_frame(
        session.client(),
        ver,
        11,
        &WardenControlMessage::Exec(sh_exec(&script, Some(300))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("timeout reply");
    let elapsed = started.elapsed();

    assert_eq!(hdr.correlation_id, 11);
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout took too long: {elapsed:?}"
    );
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -110, .. })
        ),
        "expected -110 (ETIMEDOUT), got {msg:?}"
    );

    let content = fs::read_to_string(&pid_file).expect("recorded pid file should exist");
    let pids: Vec<u32> = content
        .lines()
        .map(|l| l.trim().parse::<u32>().expect("numeric pid"))
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "expected two recorded sleep pids: {content:?}"
    );
    for pid in pids {
        assert_pid_gone(pid, Duration::from_secs(1));
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn output_cap_fails_with_e2big_and_does_not_hang() {
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // Exceeding MAX_EXEC_OUTPUT_BYTES on stdout fails with -7 (-E2BIG), matching warden, without hanging.
    let started = Instant::now();
    send_frame(
        session.client(),
        ver,
        1,
        &WardenControlMessage::Exec(sh_exec(
            &format!("head -c {} /dev/zero", MAX_EXEC_OUTPUT_BYTES + 4096),
            Some(5000),
        )),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("cap reply");
    assert_eq!(hdr.correlation_id, 1);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "output cap check hung"
    );
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -7, .. })
        ),
        "expected -7 (E2BIG), got {msg:?}"
    );

    // Exceeding MAX_EXEC_OUTPUT_BYTES on stderr also fails with -7 (-E2BIG).
    send_frame(
        session.client(),
        ver,
        2,
        &WardenControlMessage::Exec(sh_exec(
            &format!("head -c {} /dev/zero >&2", MAX_EXEC_OUTPUT_BYTES + 1),
            Some(5000),
        )),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("stderr cap reply");
    assert_eq!(hdr.correlation_id, 2);
    assert!(
        matches!(
            msg,
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -7, .. })
        ),
        "expected -7 (E2BIG) for stderr overflow, got {msg:?}"
    );

    // Writing exactly MAX_EXEC_OUTPUT_BYTES succeeds.
    send_frame(
        session.client(),
        ver,
        3,
        &WardenControlMessage::Exec(sh_exec(
            &format!("head -c {MAX_EXEC_OUTPUT_BYTES} /dev/zero"),
            Some(5000),
        )),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("exact cap reply");
    assert_eq!(hdr.correlation_id, 3);
    match msg {
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout,
            stderr,
        }) => {
            assert_eq!(stdout.len(), MAX_EXEC_OUTPUT_BYTES);
            assert!(stderr.is_empty());
        }
        other => panic!("expected Exited with exact cap stdout, got {other:?}"),
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn drains_inherited_pipe_writer_until_eof() {
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let started = Instant::now();
    send_frame(
        session.client(),
        ver,
        15,
        &WardenControlMessage::Exec(sh_exec("(sleep 0.5; echo late) & echo early", Some(5000))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("inherited pipe reply");
    let elapsed = started.elapsed();

    assert_eq!(hdr.correlation_id, 15);
    assert!(
        elapsed >= Duration::from_millis(400),
        "returned before background writer finished: {elapsed:?}"
    );
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout: b"early\nlate\n".to_vec(),
            stderr: Vec::new(),
        })
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn concurrency_limit_and_out_of_order_correlation_ids() {
    const LIMIT: usize = 3;
    let cfg = AgentConfig {
        max_concurrent_execs: LIMIT,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(1);

    // Send LIMIT long execs with staggered durations (longest first) plus one extra immediately.
    let commands = [
        (101u64, "sleep 0.55; printf first"),
        (102u64, "sleep 0.35; printf second"),
        (103u64, "sleep 0.15; printf third"),
        (104u64, "printf busy"),
    ];
    for (corr, script) in commands {
        send_frame(
            session.client(),
            ver,
            corr,
            &WardenControlMessage::Exec(sh_exec(script, Some(5000))),
        );
    }

    let mut order = Vec::new();
    let mut results = BTreeMap::new();
    for _ in 0..commands.len() {
        let (hdr, msg) = recv_frame(session.client()).expect("exec reply");
        order.push(hdr.correlation_id);
        results.insert(hdr.correlation_id, msg);
    }

    let busy_count = results
        .values()
        .filter(|m| {
            matches!(
                m,
                WardenControlMessage::ExecResult(WardenExecResult::Failed { code: -16, .. })
            )
        })
        .count();
    assert_eq!(
        busy_count, 1,
        "expected exactly one busy (-16) reply: {results:?}"
    );
    assert!(matches!(
        results.get(&104),
        Some(WardenControlMessage::ExecResult(WardenExecResult::Failed {
            code: -16,
            ..
        }))
    ));
    assert_eq!(
        results.get(&101),
        Some(&WardenControlMessage::ExecResult(
            WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"first".to_vec(),
                stderr: Vec::new(),
            }
        ))
    );
    assert_eq!(
        results.get(&102),
        Some(&WardenControlMessage::ExecResult(
            WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"second".to_vec(),
                stderr: Vec::new(),
            }
        ))
    );
    assert_eq!(
        results.get(&103),
        Some(&WardenControlMessage::ExecResult(
            WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"third".to_vec(),
                stderr: Vec::new(),
            }
        ))
    );
    let pos_103 = order.iter().position(|&id| id == 103).unwrap();
    let pos_101 = order.iter().position(|&id| id == 101).unwrap();
    assert!(
        pos_103 < pos_101,
        "expected shorter exec (103) to finish before longer exec (101): order={order:?}"
    );

    // Slots are released once commands finish.
    send_frame(
        session.client(),
        ver,
        105,
        &WardenControlMessage::Exec(sh_exec("printf after", Some(5000))),
    );
    let (hdr, msg) = recv_frame(session.client()).expect("post-burst exec reply");
    assert_eq!(hdr.correlation_id, 105);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 0,
            stdout: b"after".to_vec(),
            stderr: Vec::new(),
        })
    );

    assert!(session.close_and_join().is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn session_close_kills_and_reaps_running_command() {
    let tmp = TempDir::new("session-close");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "sleep 30 & p1=$!; printf '%s\\n%s\\n' \"$$\" \"$p1\" > '{}' && mv '{}' '{}'; wait",
        pid_tmp.display(),
        pid_tmp.display(),
        pid_file.display()
    );
    send_frame(
        session.client(),
        ver,
        42,
        &WardenControlMessage::Exec(sh_exec(&script, Some(30_000))),
    );

    let content = wait_for_file(&pid_file, Duration::from_secs(3));
    let pids: Vec<u32> = content
        .lines()
        .map(|l| l.trim().parse::<u32>().expect("numeric pid"))
        .collect();
    assert_eq!(pids.len(), 2, "expected shell and sleep pids: {content:?}");

    let started = Instant::now();
    let res = session.close_and_join();
    assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "session shutdown took too long: {:?}",
        started.elapsed()
    );

    for pid in pids {
        assert_pid_gone(pid, Duration::from_secs(1));
    }
}

#[test]
fn binary_stdio_roundtrip_and_version_flag() {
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

    send_frame(
        &mut stdin,
        ver,
        2,
        &WardenControlMessage::Exec(sh_exec("printf hello-vivid; exit 5", Some(5000))),
    );
    let (hdr, msg) = recv_frame(&mut stdout).expect("ExecResult from binary");
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 5,
            stdout: b"hello-vivid".to_vec(),
            stderr: Vec::new(),
        })
    );

    drop(stdin);
    let mut rest = Vec::new();
    let _ = stdout.read_to_end(&mut rest);
    assert!(rest.is_empty(), "unexpected trailing bytes: {rest:?}");

    let status = child.wait();
    assert!(status.success(), "expected exit 0, got {status:?}");
}
