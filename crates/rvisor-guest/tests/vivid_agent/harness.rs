use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use rvisor_guest::BINARY_VERSION_TAG;
use rvisor_guest::agent::{AgentConfig, AgentError, serve};
use rvisor_protocol::{
    FrameHeader, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, WardenControlMessage,
    WardenExec, WardenExecResult,
};

pub(crate) const LONG_TIMEOUT_MS: u64 = 30_000;
pub(crate) const SHORT_TIMEOUT_MS: u64 = 1_500;
pub(crate) const WAIT_DEADLINE: Duration = Duration::from_secs(10);
pub(crate) const CANCEL_DEADLINE: Duration = Duration::from_secs(5);

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn require_sh() -> bool {
    if Path::new("/bin/sh").is_file() {
        true
    } else {
        eprintln!("skipping test: /bin/sh is missing");
        false
    }
}

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-agent-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub(crate) fn inner_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    pub(crate) fn wait(mut self) -> std::process::ExitStatus {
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

pub(crate) struct PidGuard(Vec<Pid>);

impl PidGuard {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn track(&mut self, pid: Pid) {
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

pub(crate) struct AgentSession {
    client: Option<UnixStream>,
    introduced: bool,
    done_rx: mpsc::Receiver<Result<(), AgentError>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AgentSession {
    pub(crate) fn start(config: AgentConfig) -> Self {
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

    pub(crate) fn client(&mut self) -> &mut UnixStream {
        self.client.as_mut().expect("client stream already closed")
    }

    pub(crate) fn handshake(&mut self, correlation_id: u64) -> u16 {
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

    pub(crate) fn send(&mut self, version: u16, corr_id: u64, msg: &WardenControlMessage) {
        send_frame(self.client(), version, corr_id, msg);
    }

    pub(crate) fn send_raw(&mut self, bytes: &[u8]) {
        self.client().write_all(bytes).expect("write raw bytes");
        self.client().flush().expect("flush raw bytes");
    }

    pub(crate) fn recv_exec(&mut self, corr_id: u64) -> WardenExecResult {
        let (hdr, msg) = recv_frame(self.client()).expect("expected ExecResult frame");
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            WardenControlMessage::ExecResult(res) => res,
            other => panic!("expected ExecResult, got {other:?}"),
        }
    }

    pub(crate) fn exec(&mut self, version: u16, corr_id: u64, req: WardenExec) -> WardenExecResult {
        self.send(version, corr_id, &WardenControlMessage::Exec(req));
        self.recv_exec(corr_id)
    }

    pub(crate) fn recv_error_code(&mut self, corr_id: u64) -> i32 {
        let (hdr, msg) = recv_frame(self.client()).expect("expected Error frame");
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            WardenControlMessage::Error { code, .. } => code,
            other => panic!("expected Error frame, got {other:?}"),
        }
    }

    pub(crate) fn close_and_join(mut self) -> Result<(), AgentError> {
        drop(self.client.take());
        let res = self.done_rx.recv().expect("agent thread panicked");
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        res
    }

    pub(crate) fn close_and_join_timeout(
        mut self,
        timeout: Duration,
        label: &str,
    ) -> Result<(), AgentError> {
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

    pub(crate) fn expect_eof_and_malformed(mut self) {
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

pub(crate) fn agent_info() -> WardenControlMessage {
    WardenControlMessage::AgentInfo {
        agent_version: BINARY_VERSION_TAG.to_owned(),
        guest_os: std::env::consts::OS.to_owned(),
        guest_arch: std::env::consts::ARCH.to_owned(),
    }
}

pub(crate) fn send_default_frame<W: Write>(
    writer: &mut W,
    corr_id: u64,
    msg: &WardenControlMessage,
) {
    let bytes = msg.encode_frame(corr_id).expect("encode_frame");
    writer.write_all(&bytes).expect("write frame");
    writer.flush().expect("flush frame");
}

pub(crate) fn send_frame<W: Write>(
    writer: &mut W,
    version: u16,
    corr_id: u64,
    msg: &WardenControlMessage,
) {
    let bytes = msg
        .encode_frame_with_version(version, corr_id)
        .expect("encode_frame_with_version");
    writer.write_all(&bytes).expect("write frame");
    writer.flush().expect("flush frame");
}

pub(crate) fn recv_frame<R: Read>(reader: &mut R) -> Option<(FrameHeader, WardenControlMessage)> {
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

pub(crate) fn sh_exec(script: &str, timeout_ms: u64) -> WardenExec {
    WardenExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms,
    }
}

pub(crate) fn exited(exit_code: i32, stdout: &[u8], stderr: &[u8]) -> WardenExecResult {
    WardenExecResult::Exited {
        exit_code,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    }
}

pub(crate) fn assert_failed_code(res: WardenExecResult, expected: i32) {
    assert!(
        matches!(res, WardenExecResult::Failed { code, .. } if code == expected),
        "expected Failed({expected}), got {res:?}"
    );
}

pub(crate) fn make_fifo(path: &Path) {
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

pub(crate) fn release_fifo(path: &Path) {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open fifo for write");
    let _ = f.write_all(b"\n");
}

pub(crate) fn wait_for_file(path: &Path, timeout: Duration) -> String {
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

pub(crate) fn parse_pid(raw: &str) -> Pid {
    let n: i32 = raw.trim().parse().expect("numeric pid");
    Pid::from_raw(n).expect("positive pid")
}

pub(crate) fn assert_pid_gone(pid: Pid, timeout: Duration) {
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

pub(crate) fn assert_pid_reaped_now(pid: Pid) {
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
pub(crate) fn detached_descendant_cmd(
    daemon_pid: &Path,
    ready_fifo: &Path,
    hold_fifo: &Path,
) -> String {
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
