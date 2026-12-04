//! Command-backed and default host GPU scrubbers.

use std::io::{self, Write};
#[cfg(target_os = "linux")]
use std::io::{ErrorKind, Read};
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(target_os = "linux")]
use std::thread;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::{
    GpuHealthChecker, GpuScrubber, GpuSlotKey, HealthError, HealthReport, ScrubError, ScrubReport,
};

#[cfg(target_os = "linux")]
use super::lifecycle::current_process_uid;

/// [`super::PersistedGpuScrubAdapter`] without an external hardware scrubber injected.
///
/// Fails with [`ScrubError::Transient`] so unverified cards remain `Dirty` until
/// an explicit hardware scrubber or operator recovery runs.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DefaultHostGpuScrubber;

impl GpuScrubber for DefaultHostGpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
        Err(ScrubError::Transient(format!(
            "no hardware GPU scrubber configured for slot minor {}",
            slot.host_minor
        )))
    }
}

/// Conservative default [`GpuHealthChecker`] paired with [`DefaultHostGpuScrubber`].
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DefaultHostGpuHealthChecker;

impl GpuHealthChecker for DefaultHostGpuHealthChecker {
    fn check_health(&mut self, slot: &GpuSlotKey) -> Result<HealthReport, HealthError> {
        Err(HealthError::new(format!(
            "no hardware GPU health checker configured for slot minor {}",
            slot.host_minor
        )))
    }
}

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct CommandGpuScrubber {
    pub worker_binary: PathBuf,
    pub command: PathBuf,
    pub timeout: Duration,
    pub stop: Arc<AtomicBool>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub temp_root: PathBuf,
}

#[cfg(target_os = "linux")]
struct ScrubTempDir(PathBuf);

#[cfg(target_os = "linux")]
impl ScrubTempDir {
    fn create(root: &Path, uid: Option<u32>, gid: Option<u32>) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(root)?;
        if uid.is_some_and(|u| u != 0) && current_process_uid() == 0 {
            let _ = std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o711));
        }
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("scrub-{}-{seq}", std::process::id()));
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        if (uid.is_some() || gid.is_some()) && current_process_uid() == 0 {
            rustix::fs::chown(
                &dir,
                uid.map(rustix::fs::Uid::from_raw),
                gid.map(rustix::fs::Gid::from_raw),
            )
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
        }
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(target_os = "linux")]
impl Drop for ScrubTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
const SCRUB_REAP_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(target_os = "linux")]
struct ScrubChild(Option<Child>);

#[cfg(target_os = "linux")]
impl ScrubChild {
    // A successful group signal queues SIGKILL. A surviving descendant can still
    // hold a descriptor until it exits. Zombies have already closed theirs.
    fn group_quiescent(group: rustix::process::Pid) -> io::Result<bool> {
        use rustix::process::test_kill_process_group;
        match test_kill_process_group(group) {
            Err(rustix::io::Errno::SRCH) => return Ok(true),
            result => result?,
        }
        let pgid = group.as_raw_nonzero().to_string();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if !entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            {
                continue;
            }
            let stat = match std::fs::read(entry.path().join("stat")) {
                Err(e)
                    if e.kind() == ErrorKind::NotFound
                        || e.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
                {
                    continue;
                }
                result => result?,
            };
            // comm may contain spaces, closing parentheses and non-UTF8 bytes.
            let tail = stat.rsplit(|&c| c == b')').next().unwrap_or_default();
            let mut fields = tail
                .split(|c| c.is_ascii_whitespace())
                .filter(|s| !s.is_empty());
            let state = fields.next();
            if fields.nth(1) == Some(pgid.as_bytes()) && !matches!(state, Some(b"Z" | b"X" | b"x"))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        use rustix::process::{Pid, Signal, kill_process_group};
        let mut child = self.0.take().expect("child still owned");
        let group = Pid::from_child(&child);
        let kill = kill_process_group(group, Signal::KILL);
        if kill.is_err() {
            let _ = child.kill();
        }
        let deadline = Instant::now() + SCRUB_REAP_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                kill?;
                while !Self::group_quiescent(group)? {
                    if Instant::now() >= deadline {
                        return Err(io::Error::other(
                            "scrub command group still live after kill",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "scrub command reap timed out after group kill",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ScrubChild {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.kill_and_reap();
        }
    }
}

pub(super) struct LastOutputLine {
    verdict: String,
    matched: Option<usize>,
    nonblank: bool,
    pub(super) last_clean: bool,
    line: Vec<u8>,
    last: String,
}

impl LastOutputLine {
    pub(super) fn new(uuid: GpuUuid) -> Self {
        Self {
            verdict: format!("scrub: clean card={uuid}"),
            matched: Some(0),
            nonblank: false,
            last_clean: false,
            line: Vec::new(),
            last: String::new(),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn append(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.end_line();
                continue;
            }
            self.nonblank |= !matches!(b, b' ' | 9..=13);
            if let Some(i) = self.matched {
                self.matched = match self.verdict.as_bytes().get(i) {
                    Some(&expected) if expected == b => Some(i + 1),
                    None if i == self.verdict.len() && b == b' ' => Some(i + 1),
                    None if i > self.verdict.len() => Some(i),
                    _ => None,
                };
            }
            if self.line.len() < 4096 {
                self.line.push(b);
            }
        }
    }

    pub(super) fn end_line(&mut self) {
        if self.nonblank {
            self.last_clean = self.matched.is_some_and(|n| n >= self.verdict.len());
            self.last = String::from_utf8_lossy(&self.line).into_owned();
        }
        self.line.clear();
        self.matched = Some(0);
        self.nonblank = false;
    }
}

impl CommandGpuScrubber {
    #[cfg(not(target_os = "linux"))]
    fn run(
        &self,
        _: &GpuSlotKey,
        _: &mut LastOutputLine,
        _: &mut Option<ExitStatus>,
    ) -> io::Result<()> {
        Err(io::Error::other("the GPU scrub command requires Linux"))
    }

    #[cfg(target_os = "linux")]
    fn run(
        &self,
        slot: &GpuSlotKey,
        line: &mut LastOutputLine,
        status: &mut Option<ExitStatus>,
    ) -> io::Result<()> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        use std::os::unix::process::CommandExt;
        if slot.mig_gi_id.is_some() {
            return Err(io::Error::other(
                "the GPU scrub command cannot scrub a MIG slice",
            ));
        }
        let (mut reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let writer = OwnedFd::from(writer);
        // Declare `_tmpdir` BEFORE `child` so Rust's reverse-drop order always kills and
        // reaps the scrub process group before removing its per-scrub `TMPDIR` (#2480).
        let tmpdir = ScrubTempDir::create(&self.temp_root, self.uid, self.gid)?;
        let start = Instant::now();
        let mut cmd = Command::new(&self.worker_binary);
        cmd.args(["--personality", "bare", "--exec"])
            .arg(&self.command)
            .arg(std::process::id().to_string())
            .arg("--")
            .arg(&self.command)
            .arg(slot.uuid.to_string())
            .env("TMPDIR", tmpdir.path())
            // With `noexec` in these a shell runs nothing and exits 0.
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer.try_clone()?))
            .stderr(Stdio::from(writer));
        if let Some(gid) = self.gid {
            cmd.gid(gid);
        }
        if let Some(uid) = self.uid {
            cmd.uid(uid);
        }
        let mut child = ScrubChild(Some(cmd.spawn()?));
        let group = Pid::from_child(child.0.as_ref().unwrap());
        let exited = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let mut failure = None;
        let mut buf = [0; 8192];
        loop {
            if status.is_none() {
                failure = if self.stop.load(Ordering::Acquire) {
                    Some("worker shutting down")
                } else if start.elapsed() >= self.timeout {
                    Some("scrub command timed out")
                } else {
                    None
                };
                if failure.is_some() || waitid(WaitId::Pid(group), exited)?.is_some() {
                    *status = Some(child.kill_and_reap()?);
                }
            }
            // Snapshot queued output after exit: descendants may still hold the writer.
            if status.is_some() {
                reader.shutdown(std::net::Shutdown::Read)?;
            }
            match reader.read(&mut buf) {
                Ok(n) if n > 0 => {
                    line.append(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() != ErrorKind::WouldBlock => return Err(e),
                _ => {}
            }
            if let Some(status) = status {
                return match failure {
                    Some(reason) => Err(io::Error::other(reason)),
                    None if status.success() => Ok(()),
                    None => Err(io::Error::other("scrub command failed")),
                };
            }
            thread::sleep(
                Duration::from_millis(10).min(self.timeout.saturating_sub(start.elapsed())),
            );
        }
    }
}

impl GpuScrubber for CommandGpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
        let mut output = LastOutputLine::new(slot.uuid);
        let mut status = None;
        let result = self.run(slot, &mut output, &mut status);
        output.end_line();
        // Exit 0 alone is also what an interpreter that ran nothing answers.
        let result = match result {
            Ok(()) if !output.last_clean => Err(io::Error::other(
                "scrub command exited 0 without its clean line",
            )),
            result => result,
        };
        let status = status.map_or_else(|| "unavailable".into(), |s| s.to_string());
        let outcome = result
            .as_ref()
            .map_or_else(|e| e.to_string(), |_| "success".into());
        let message = format!("{outcome}; {status}; {}", output.last);
        let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrub {slot:?}: {message}");
        result
            .map(|()| ScrubReport::default())
            .map_err(|_| ScrubError::Transient(message))
    }
}

impl GpuHealthChecker for CommandGpuScrubber {
    fn check_health(&mut self, _: &GpuSlotKey) -> Result<HealthReport, HealthError> {
        Ok(HealthReport {
            canary_passed: true,
            uncorrectable_ecc_errors: 0,
        })
    }
}
