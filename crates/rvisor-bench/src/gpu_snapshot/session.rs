use crate::drain::ChildGuard;
use rvisor_blob::BlobClass;
use rvisor_blob::BlobId;
use rvisor_blob::BlobStore;
use rvisor_blob::IndexKind;
use rvisor_protocol::ExitRecord;
use rvisor_protocol::FrameHeader;
use rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION;
use rvisor_protocol::PROTOCOL_VERSION;
use rvisor_protocol::SnapshotParts as ProtoParts;
use rvisor_protocol::WardenControlMessage;
use rvisor_protocol::WardenExec;
use rvisor_protocol::WardenExecResult;
use rvisor_protocol::WardenSnapshotCommitted;
use rvisor_warden_gpu::snapshot::GPU_SNAPSHOT_MAGIC;
use rvisor_warden_gpu::snapshot::GpuSnapshotImage;
use std::env;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::*;

pub(crate) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub(crate) fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn spawn_gpuio_broker(
    broker_bin: &Path,
    sock_path: &Path,
) -> Result<ChildGuard, String> {
    let child = Command::new(broker_bin)
        .arg("--socket")
        .arg(sock_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn `{}`: {e}", broker_bin.display()))?;
    let mut guard = ChildGuard::new(child);

    let deadline = Instant::now() + BROKER_READY_TIMEOUT;
    while Instant::now() < deadline {
        if sock_path.exists() {
            return Ok(guard);
        }
        if let Ok(Some(status)) = guard.inner_mut().try_wait() {
            guard.mark_reaped();
            return Err(format!(
                "gpuio broker exited early with {status} before creating {}",
                sock_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!(
        "timed out waiting for gpuio broker socket {}",
        sock_path.display()
    ))
}

pub(crate) fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(String, String, Duration), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;
    let mut guard = ChildGuard::new(child);
    let mut stdout_pipe = guard.inner_mut().stdout.take();
    let mut stderr_pipe = guard.inner_mut().stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let status = loop {
        match guard.inner_mut().try_wait() {
            Ok(Some(st)) => {
                guard.mark_reaped();
                break st;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_and_wait();
                    return Err(format!("command timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                guard.kill_and_wait();
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!("command exited with {status}: {detail}"));
    }
    Ok((stdout, stderr, elapsed))
}

pub(crate) fn parse_blob_id_hex(hex: &str) -> Result<BlobId, String> {
    if hex.len() != BlobId::WIRE_LEN * 2 {
        return Err(format!("invalid BlobId hex length: {}", hex.len()));
    }
    let mut bytes = [0u8; BlobId::WIRE_LEN];
    for (idx, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|_| "non-UTF8 BlobId hex".to_owned())?;
        bytes[idx] =
            u8::from_str_radix(s, 16).map_err(|_| format!("invalid hex byte `{s}` in BlobId"))?;
    }
    Ok(BlobId::from_bytes(bytes))
}

pub(super) fn parse_ready_pid(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("READY pid=")?;
    let tok = rest.split_whitespace().next()?;
    tok.parse::<u32>().ok().filter(|&p| p > 0)
}

pub(super) const GPU_CHECKPOINT_RESUME_PREFIX: &str = "rvisor-warden: GPU checkpoint resume took ";
pub(super) const GPU_CHECKPOINT_RESUME_FAILED_PREFIX: &str =
    "rvisor-warden: GPU checkpoint resume failed after ";
pub(super) const GPU_CHECKPOINT_RESUME_SUFFIX: &str = " ms";
pub(super) const GPU_CHECKPOINT_RESUME_READ_PREFIX: &str =
    "rvisor-warden: GPU checkpoint resume read: ";

/// The rest of the first line that starts with `prefix`, waiting up to `timeout` for it.
pub(super) fn wait_for_line(
    lines: &Mutex<Vec<String>>,
    prefix: &str,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = lines.lock().ok().and_then(|g| {
            g.iter()
                .find_map(|l| l.trim().strip_prefix(prefix))
                .map(str::to_owned)
        });
        if found.is_some() || Instant::now() >= deadline {
            return found;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn parse_helper_resume_ms(lines: &[String]) -> Result<f64, String> {
    let mut found: Option<u64> = None;
    for line in lines {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(GPU_CHECKPOINT_RESUME_PREFIX) else {
            continue;
        };
        let Some(num_str) = rest.strip_suffix(GPU_CHECKPOINT_RESUME_SUFFIX) else {
            return Err(format!(
                "malformed GPU checkpoint resume timing line on warden stderr: `{trimmed}`"
            ));
        };
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid GPU checkpoint resume duration `{num_str}` in warden stderr line: `{trimmed}`"
            ));
        }
        let ms: u64 = num_str.parse().map_err(|e| {
            format!(
                "invalid GPU checkpoint resume duration `{num_str}` in warden stderr line `{trimmed}`: {e}"
            )
        })?;
        if found.is_some() {
            return Err(format!(
                "expected exactly one `{GPU_CHECKPOINT_RESUME_PREFIX}<N>{GPU_CHECKPOINT_RESUME_SUFFIX}` line on warden stderr, found multiple"
            ));
        }
        found = Some(ms);
    }
    match found {
        Some(ms) => Ok(ms as f64),
        None => Err(format!(
            "missing `{GPU_CHECKPOINT_RESUME_PREFIX}<N>{GPU_CHECKPOINT_RESUME_SUFFIX}` line on warden stderr"
        )),
    }
}

#[cfg(unix)]
pub(crate) struct ControlWardenSession {
    child: ChildGuard,
    conn: std::os::unix::net::UnixStream,
    stdin: Option<std::process::ChildStdin>,
    stdout_rx: mpsc::Receiver<String>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stdout_log: StampedLog,
}

/// Every stdout line of a child with the wall-clock time, in nanoseconds, it was read at.
pub(crate) type StampedLog = Arc<Mutex<Vec<(u64, String)>>>;

pub(crate) fn realtime_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

#[cfg(unix)]
impl ControlWardenSession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        warden: &Path,
        control_sock: &Path,
        blob_dir: &Path,
        exit_journal: &Path,
        broker_sock: &Path,
        driver: &str,
        gpu_spec: &str,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(warden);
        cmd.args([
            "--control-socket",
            control_sock.to_str().ok_or("non-UTF8 control_sock")?,
            "--blob-dir",
            blob_dir.to_str().ok_or("non-UTF8 blob_dir")?,
            "--exit-journal",
            exit_journal.to_str().ok_or("non-UTF8 exit_journal")?,
            "--gpu-broker",
            broker_sock.to_str().ok_or("non-UTF8 broker_sock")?,
            "--nvidia-driver",
            driver,
            "--nvidia-gpu",
            gpu_spec,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn `{}`: {e}", warden.display()))?;
        let mut guard = ChildGuard::new(child);
        let stdin = guard.inner_mut().stdin.take();
        let stdout = guard
            .inner_mut()
            .stdout
            .take()
            .ok_or("missing warden stdout")?;
        let stderr = guard
            .inner_mut()
            .stderr
            .take()
            .ok_or("missing warden stderr")?;

        let (tx, rx) = mpsc::channel();
        let stdout_log = StampedLog::default();
        let log = Arc::clone(&stdout_log);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(mut g) = log.lock() {
                    g.push((realtime_ns(), line.clone()));
                }
                let _ = tx.send(line);
            }
        });
        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let stderr_clone = Arc::clone(&stderr_lines);
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut g) = stderr_clone.lock()
                    && g.len() < 128
                {
                    g.push(line);
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match std::os::unix::net::UnixStream::connect(control_sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    if let Ok(Some(st)) = guard.inner_mut().try_wait() {
                        guard.mark_reaped();
                        let err_tail = stderr_lines
                            .lock()
                            .map(|g| g.join(" | "))
                            .unwrap_or_default();
                        return Err(format!(
                            "rvisor-warden exited before control socket ready ({st}): {err_tail}"
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(format!(
                        "connect to control socket `{}` failed: {e}",
                        control_sock.display()
                    ));
                }
            }
        };
        let _ = conn.set_read_timeout(Some(SCENARIO_TIMEOUT));
        let _ = conn.set_write_timeout(Some(SCENARIO_TIMEOUT));
        let mut session = Self {
            child: guard,
            conn,
            stdin,
            stdout_rx: rx,
            stderr_lines,
            stdout_log,
        };
        session.send(
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
            0,
        )?;
        match session.recv()? {
            WardenControlMessage::HelloAck { .. } => Ok(session),
            other => Err(format!("control Hello expected HelloAck, got {other:?}")),
        }
    }

    pub(crate) fn stdout_log(&self) -> StampedLog {
        Arc::clone(&self.stdout_log)
    }

    pub(crate) fn pid(&mut self) -> u32 {
        self.child.inner_mut().id()
    }

    pub(crate) fn control_writer(&self) -> Result<std::os::unix::net::UnixStream, String> {
        self.conn
            .try_clone()
            .map_err(|e| format!("clone control socket: {e}"))
    }

    pub(crate) fn wait_for_exit(&mut self) -> Result<std::process::ExitStatus, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let error = loop {
            match self.child.inner_mut().try_wait() {
                Ok(Some(status)) => {
                    self.child.mark_reaped();
                    return Ok(status);
                }
                Err(e) => break format!("try_wait warden: {e}"),
                Ok(None) => {}
            }
            if Instant::now() >= deadline {
                break "warden did not exit within 30s".to_owned();
            }
            thread::sleep(Duration::from_millis(10));
        };
        match self.child.kill_and_wait_for(REAP_TIMEOUT) {
            Ok(()) => Err(error),
            Err(e) => Err(format!("{error}; warden {e}")),
        }
    }

    pub(crate) fn set_read_timeout(&mut self, timeout: Duration) {
        let _ = self.conn.set_read_timeout(Some(timeout));
    }

    pub(crate) fn stderr_summary(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|g| g.join(" | "))
            .unwrap_or_default()
    }

    fn stderr_line(&self, prefix: &str, timeout: Duration) -> Option<String> {
        wait_for_line(&self.stderr_lines, prefix, timeout)
    }

    /// The warden writes a failed resume's timing lines before its `Error` frame, but the
    /// reader of its stderr pipe may trail the frame.
    pub(crate) fn wait_resume_failure_lines(&self) {
        let _ = self.stderr_line(GPU_CHECKPOINT_RESUME_FAILED_PREFIX, Duration::from_secs(2));
        let _ = self.stderr_line(
            GPU_CHECKPOINT_RESUME_READ_PREFIX,
            Duration::from_millis(500),
        );
    }

    pub(crate) fn resume_read_line(&self, timeout: Duration) -> String {
        self.stderr_line(GPU_CHECKPOINT_RESUME_READ_PREFIX, timeout)
            .unwrap_or_default()
    }

    pub(crate) fn helper_failed_ms(&self) -> Option<f64> {
        self.stderr_line(GPU_CHECKPOINT_RESUME_FAILED_PREFIX, Duration::from_secs(2))?
            .strip_suffix(GPU_CHECKPOINT_RESUME_SUFFIX)?
            .parse::<u64>()
            .ok()
            .map(|ms| ms as f64)
    }

    pub(crate) fn wait_helper_resume_ms(&self, timeout: Duration) -> Result<f64, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot: Vec<String> = self
                .stderr_lines
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            if snapshot
                .iter()
                .any(|l| l.trim().starts_with(GPU_CHECKPOINT_RESUME_PREFIX))
            {
                return parse_helper_resume_ms(&snapshot);
            }
            if Instant::now() >= deadline {
                return parse_helper_resume_ms(&snapshot)
                    .map_err(|e| format!("{e} (stderr: {})", snapshot.join(" | ")));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(crate) fn send(&mut self, msg: &WardenControlMessage, seq: u64) -> Result<(), String> {
        Self::send_on(&mut self.conn, msg, seq)
    }

    pub(crate) fn send_on(
        conn: &mut std::os::unix::net::UnixStream,
        msg: &WardenControlMessage,
        seq: u64,
    ) -> Result<(), String> {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, seq)
            .map_err(|e| format!("encode control frame: {e}"))?;
        conn.write_all(&frame)
            .map_err(|e| format!("write control frame: {e}"))
    }

    pub(crate) fn recv(&mut self) -> Result<WardenControlMessage, String> {
        self.recv_frame().map(|(_, message)| message)
    }

    pub(crate) fn recv_frame(&mut self) -> Result<(u64, WardenControlMessage), String> {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        self.conn.read_exact(&mut hdr).map_err(|e| {
            format!(
                "read control header failed: {e} (stderr: {})",
                self.stderr_summary()
            )
        })?;
        let len = FrameHeader::decode(&hdr)
            .map_err(|e| format!("decode control header: {e}"))?
            .payload_len as usize;
        let mut full = hdr.to_vec();
        full.resize(FrameHeader::WIRE_LEN + len, 0);
        self.conn
            .read_exact(&mut full[FrameHeader::WIRE_LEN..])
            .map_err(|e| {
                format!(
                    "read control payload failed: {e} (stderr: {})",
                    self.stderr_summary()
                )
            })?;
        WardenControlMessage::decode_frame(&full)
            .map(|(header, message)| (header.correlation_id, message))
            .map_err(|e| format!("decode control message: {e}"))
    }

    pub(super) fn wait_stdout_line<F>(
        &self,
        pred: F,
        timeout: Duration,
    ) -> Result<(String, Vec<String>), String>
    where
        F: Fn(&str) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!(
                    "timed out waiting for stdout line; saw={seen:?}; stderr={}",
                    self.stderr_summary()
                ));
            }
            match self.stdout_rx.recv_timeout(rem) {
                Ok(line) => {
                    if pred(&line) {
                        return Ok((line, seen));
                    }
                    seen.push(line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for stdout line; saw={seen:?}; stderr={}",
                        self.stderr_summary()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "warden stdout closed before expected line; saw={seen:?}; stderr={}",
                        self.stderr_summary()
                    ));
                }
            }
        }
    }

    pub(super) fn write_stdin_line(&mut self) -> Result<(), String> {
        let Some(ref mut stdin) = self.stdin else {
            return Err("warden stdin already closed".to_owned());
        };
        stdin
            .write_all(b"verify\n")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("write warden stdin: {e}"))
    }

    fn exec(&mut self, seq: u64, argv: Vec<String>) -> Result<WardenExecResult, String> {
        self.send(
            &WardenControlMessage::Exec(WardenExec {
                argv,
                env: Vec::new(),
                workdir: None,
                timeout_ms: 30_000,
            }),
            seq,
        )?;
        match self.recv()? {
            WardenControlMessage::ExecResult(res) => Ok(res),
            WardenControlMessage::Error { code, message } => {
                Err(format!("warden Exec error ({code}): {message}"))
            }
            other => Err(format!("unexpected response to Exec: {other:?}")),
        }
    }

    pub(crate) fn wait_exited(&mut self) -> Result<ExitRecord, String> {
        loop {
            match self.recv()? {
                WardenControlMessage::Exited(rec) => return Ok(rec),
                WardenControlMessage::Error { code, message } => {
                    return Err(format!("warden error before Exited ({code}): {message}"));
                }
                _ => {}
            }
        }
    }

    pub(crate) fn finish(mut self) -> Result<(), String> {
        drop(self.stdin.take());
        drop(self.conn);
        let stderr_summary = || {
            self.stderr_lines
                .lock()
                .map(|g| g.join(" | "))
                .unwrap_or_default()
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.inner_mut().try_wait() {
                Ok(Some(st)) => {
                    self.child.mark_reaped();
                    if st.success() {
                        return Ok(());
                    }
                    return Err(format!("warden exited with {st}: {}", stderr_summary()));
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    self.child.kill_and_wait();
                    return Err(format!(
                        "warden did not exit within 15s: {}",
                        stderr_summary()
                    ));
                }
                Err(e) => {
                    self.child.kill_and_wait();
                    return Err(format!("try_wait warden: {e}"));
                }
            }
        }
    }
}

pub(super) fn check_guest_state_running(
    #[cfg(unix)] session: &mut ControlWardenSession,
    seq: u64,
    pid: u32,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let res = session.exec(
            seq,
            vec!["/bench/ckpt".into(), "state".into(), pid.to_string()],
        )?;
        match res {
            WardenExecResult::Exited {
                exit_code: 0,
                stdout,
                ..
            } => {
                let line = String::from_utf8_lossy(&stdout).trim().to_owned();
                if !line.starts_with("state=running") {
                    return Err(format!(
                        "expected target pid {pid} state=running, got `{line}`"
                    ));
                }
                Ok(line)
            }
            WardenExecResult::Exited {
                exit_code,
                stdout,
                stderr,
            } => Err(format!(
                "ckpt state {pid} exited {exit_code}: stdout=`{}` stderr=`{}`",
                String::from_utf8_lossy(&stdout).trim(),
                String::from_utf8_lossy(&stderr).trim()
            )),
            WardenExecResult::Failed { code, message } => {
                Err(format!("ckpt state {pid} exec failed ({code}): {message}"))
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (seq, pid);
        Err("control socket GPU snapshot requires Unix".to_owned())
    }
}

/// The UUID the guest of a `--nvidia-gpu` spec sees: its `guest-uuid`, or the card's own.
pub(super) fn spec_visible_uuid(gpu_spec: &str) -> Option<&str> {
    let field = |key: &str| gpu_spec.split(',').find_map(|f| f.strip_prefix(key));
    field("guest-uuid=").or_else(|| field("uuid="))
}

/// Verify that a committed GPU snapshot manifest exists in `store`, reported
/// `bytes_written > 0`, carries `SnapshotParts::GPU`, has `IndexKind::Manifest`,
/// and references a valid `GpuSnapshotImage` data blob for the UUID `gpu_spec`'s guest sees.
pub(crate) fn verify_committed_gpu_manifest(
    store: &dyn BlobStore,
    committed: &WardenSnapshotCommitted,
    gpu_spec: &str,
) -> Result<(), String> {
    if committed.bytes_written == 0 {
        return Err("committed GPU snapshot reported bytes_written == 0".to_owned());
    }
    if !committed.captured_parts.contains(ProtoParts::GPU) {
        return Err(format!(
            "committed snapshot manifest {:?} does not include SnapshotParts::GPU (captured_parts={:#x})",
            committed.manifest, committed.captured_parts.0
        ));
    }
    let env = store.get_index(&committed.manifest).map_err(|e| {
        format!(
            "failed to load committed manifest {:?}: {e}",
            committed.manifest
        )
    })?;
    if env.kind != IndexKind::Manifest {
        return Err(format!(
            "committed manifest {:?} has kind {:?}, expected IndexKind::Manifest",
            committed.manifest, env.kind
        ));
    }
    let mut last_gpu_decode_err: Option<String> = None;
    for blob_id in &env.refs {
        if blob_id.tag.class() != BlobClass::Data {
            continue;
        }
        let bytes = store
            .get_verified(blob_id)
            .map_err(|e| format!("failed to verify manifest data blob {blob_id:?}: {e}"))?;
        match GpuSnapshotImage::from_bytes(&bytes) {
            Ok(image) => {
                let uuids = &image.hardware.gpu_uuids;
                if uuids.is_empty() {
                    return Err(format!(
                        "committed manifest {:?} GPU image blob {blob_id:?} has zero gpu_uuids",
                        committed.manifest
                    ));
                }
                let visible = spec_visible_uuid(gpu_spec);
                if !uuids
                    .iter()
                    .any(|u| Some(u.to_string().as_str()) == visible)
                {
                    return Err(format!(
                        "committed manifest {:?} GPU image is for {uuids:?}, not for the UUID this run's guest sees ({visible:?})",
                        committed.manifest
                    ));
                }
                return Ok(());
            }
            Err(err) => {
                if bytes.starts_with(&GPU_SNAPSHOT_MAGIC) {
                    last_gpu_decode_err = Some(format!("{blob_id:?}: {err}"));
                }
            }
        }
    }
    if let Some(err) = last_gpu_decode_err {
        Err(format!(
            "committed manifest {:?} has corrupt GPU snapshot image ({err})",
            committed.manifest
        ))
    } else {
        Err(format!(
            "committed manifest {:?} carries no GPU snapshot image",
            committed.manifest
        ))
    }
}
