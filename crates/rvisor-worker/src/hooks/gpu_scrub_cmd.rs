//! Command-backed and persisted host GPU scrubbing adapters.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::{
    CleanMarkStore, CleanMarkStoreError, FileCleanMarkStore, GpuHealthChecker, GpuLeaseState,
    GpuScrubManager, GpuScrubber, GpuSlotKey, HealthError, HealthReport, ScrubError,
    ScrubManagerError, ScrubReport,
};

use super::gpu_cleanup::{GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter};
use super::lifecycle::current_process_uid;

/// [`PersistedGpuScrubAdapter`] without an external hardware scrubber injected.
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

struct ScrubChecks {
    scrubber: Box<dyn GpuScrubber + Send>,
    health_checker: Box<dyn GpuHealthChecker + Send>,
}

pub(super) enum ScrubWake {
    Scan,
    Report(Option<Vec<GpuSlotKey>>),
}

fn read_scrub_report(
    eligible: Arc<impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static>,
    wake: mpsc::SyncSender<ScrubWake>,
    rx: &mpsc::Receiver<ScrubWake>,
    stopping: &AtomicBool,
) -> Option<Vec<GpuSlotKey>> {
    thread::spawn(move || {
        let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| eligible())).ok();
        let _ = wake.send(ScrubWake::Report(report));
    });
    while !stopping.load(Ordering::Acquire) {
        if let ScrubWake::Report(report) = rx.recv().ok()? {
            return report;
        }
    }
    None
}

pub(crate) struct ScrubThread {
    stop: Arc<AtomicBool>,
    pub(super) wake: mpsc::SyncSender<ScrubWake>,
    pub(super) thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ScrubThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.try_send(ScrubWake::Scan);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// An open failure disables both verification and writes for the entire worker run.
struct WorkerCleanMarks(Result<FileCleanMarkStore, CleanMarkStoreError>);

impl CleanMarkStore for WorkerCleanMarks {
    fn verify_clean_mark(&self, slot: &GpuSlotKey, boot: &str) -> Option<u64> {
        self.0.as_ref().ok()?.verify_clean_mark(slot, boot)
    }
    fn write_clean_mark(
        &mut self,
        slot: &GpuSlotKey,
        boot: &str,
        generation: u64,
    ) -> Result<(), CleanMarkStoreError> {
        self.0
            .as_mut()
            .map_err(|e| e.clone())?
            .write_clean_mark(slot, boot, generation)
    }
    fn remove_clean_mark(&mut self, slot: &GpuSlotKey) -> Result<(), CleanMarkStoreError> {
        self.0
            .as_mut()
            .map_err(|e| e.clone())?
            .remove_clean_mark(slot)
    }
}

pub(super) struct PersistedGpuScrubState {
    manager: GpuScrubManager<WorkerCleanMarks>,
    hold: Option<String>,
    changes: u64,
    pub(super) scrub_wake: Option<mpsc::SyncSender<ScrubWake>>,
    recovered_brokers: HashSet<JobId>,
    minor_to_slots: BTreeMap<u32, Vec<GpuSlotKey>>,
    /// Slots actively leased to handed-over jobs whose clean mark was already
    /// removed by the outgoing (blue) worker before live-upgrade cutover.
    adopted_leases: HashMap<GpuSlotKey, JobId>,
    job_slots: HashMap<JobId, Vec<GpuSlotKey>>,
    job_brokers: HashMap<JobId, PathBuf>,
    cleanups_completed: u64,
    drains_notified: u64,
}

impl PersistedGpuScrubState {
    fn unavailable(&self) -> Option<&str> {
        self.hold.as_deref().or_else(|| {
            (!self.recovered_brokers.is_empty()).then_some("waiting for recovered GPU jobs")
        })
    }

    fn check_acquisition(&self, job: JobId) -> Result<(), String> {
        if self.job_slots.contains_key(&job) {
            return Err(unfinished_cleanup(job));
        }
        self.unavailable()
            .map_or(Ok(()), |reason| Err(reason.to_owned()))
    }

    fn assign(&mut self, slots: &[GpuSlotKey], job: JobId) -> Result<(), ScrubManagerError> {
        for (index, slot) in slots.iter().enumerate() {
            if let Err(err) = self.manager.assign(slot, job) {
                for previous in &slots[..index] {
                    if let Err(err) = self.manager.release_on_crash(previous, job) {
                        let _ = writeln!(
                            io::stderr(),
                            "rvisor-worker: GPU slot {previous:?} rollback: {err}"
                        );
                    }
                }
                if index > 0 {
                    self.wake();
                }
                return Err(err);
            }
        }
        if !slots.is_empty() {
            self.job_slots.insert(job, slots.to_vec());
        }
        Ok(())
    }

    fn dirty_unadopted(&self, slot: &GpuSlotKey) -> bool {
        !self.adopted_leases.contains_key(slot)
            && self
                .manager
                .state(slot)
                .is_some_and(GpuLeaseState::is_dirty)
    }

    pub(super) fn wake(&mut self) {
        self.changes = self.changes.wrapping_add(1);
        if let Some(wake) = &self.scrub_wake {
            let _ = wake.try_send(ScrubWake::Scan);
        }
    }
}

/// Crash-safe [`GpuScrubAdapter`] backed by
/// [`rvisor_warden_gpu::scrub::GpuScrubManager`]`<`[`FileCleanMarkStore`]`>` (Issue `#70`).
///
/// Every slot starts [`GpuLeaseState::Dirty`] after a worker crash or restart unless a
/// verified clean mark for the current host boot exists on disk, and clean marks are
/// durably removed **before** leasing a slot to a tenant.
pub struct PersistedGpuScrubAdapter {
    pub(super) inner: Mutex<PersistedGpuScrubState>,
    checks: Mutex<ScrubChecks>,
}

impl fmt::Debug for PersistedGpuScrubAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let assignable = guard.manager.assignable_slots().len();
        let faulted = guard.manager.faulted_slots().len();
        f.debug_struct("PersistedGpuScrubAdapter")
            .field("assignable_slots", &assignable)
            .field("faulted_slots", &faulted)
            .field("tracked_jobs", &guard.job_slots.len())
            .field("tracked_brokers", &guard.job_brokers.len())
            .field("cleanups_completed", &guard.cleanups_completed)
            .field("drains_notified", &guard.drains_notified)
            .finish()
    }
}

impl PersistedGpuScrubAdapter {
    /// Open or initialize persisted clean-mark state under `mark_dir` for `slots` and `boot_id`.
    ///
    /// Slots without a matching persisted clean mark for `boot_id` start `Dirty` and must be
    /// scrubbed via [`Self::scrub_slot`] or [`Self::scrub_all_dirty`] before assignment.
    pub fn open(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        mark_dir: impl Into<PathBuf>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Result<Self, CleanMarkStoreError> {
        let store = FileCleanMarkStore::new(mark_dir)?;
        Ok(Self::with_store(
            slots,
            boot_id,
            Ok(store),
            scrubber,
            health_checker,
        ))
    }

    pub(crate) fn open_for_worker(
        slots: Vec<GpuSlotKey>,
        mark_dir: PathBuf,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Self {
        let store = FileCleanMarkStore::new(mark_dir).and_then(|store| {
            let clear = || -> io::Result<()> {
                for entry in std::fs::read_dir(store.dir())? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "clean") {
                        std::fs::remove_file(path)?;
                    }
                }
                Ok(())
            };
            clear().map_err(|e| {
                CleanMarkStoreError::new(format!("clear {}: {e}", store.dir().display()))
            })?;
            Ok(store)
        });
        Self::with_store(slots, Self::host_boot_id(), store, scrubber, health_checker)
    }

    fn with_store(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        store: Result<FileCleanMarkStore, CleanMarkStoreError>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Self {
        let slot_vec: Vec<GpuSlotKey> = slots.into_iter().collect();
        let mut minor_to_slots: BTreeMap<u32, Vec<GpuSlotKey>> = BTreeMap::new();
        for &slot in &slot_vec {
            let entries = minor_to_slots.entry(slot.host_minor).or_default();
            if !entries.contains(&slot) {
                entries.push(slot);
            }
        }
        let hold = store.as_ref().err().map(ToString::to_string);
        let manager = GpuScrubManager::new(slot_vec, boot_id, WorkerCleanMarks(store));
        Self {
            inner: Mutex::new(PersistedGpuScrubState {
                manager,
                hold,
                changes: 0,
                scrub_wake: None,
                recovered_brokers: HashSet::new(),
                minor_to_slots,
                adopted_leases: HashMap::new(),
                job_slots: HashMap::new(),
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
            checks: Mutex::new(ScrubChecks {
                scrubber,
                health_checker,
            }),
        }
    }

    pub(crate) fn recover(&self, recovery: io::Result<HashSet<JobId>>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let available = state.unavailable().is_none();
        match recovery {
            Ok(jobs) => state.recovered_brokers = jobs,
            Err(err) => {
                state.hold.get_or_insert_with(|| err.to_string());
            }
        }
        if available != state.unavailable().is_none() {
            state.wake();
        }
        if let Some(reason) = &state.hold {
            let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrubbing held: {reason}");
        }
    }

    /// Each pass lists dirty slots, then scrubs those that a fresh report gives.
    pub(crate) fn start_scrubbing(
        self: &Arc<Self>,
        stop: Arc<AtomicBool>,
        eligible: impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static,
    ) -> io::Result<ScrubThread> {
        self.start_scrubbing_with_log(stop, eligible, io::stderr())
    }

    pub(super) fn start_scrubbing_with_log(
        self: &Arc<Self>,
        stop: Arc<AtomicBool>,
        eligible: impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static,
        mut log: impl Write + Send + 'static,
    ) -> io::Result<ScrubThread> {
        let (wake, rx) = mpsc::sync_channel(1);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scrub_wake = Some(wake.clone());
        let adapter = Arc::clone(self);
        let stopping = Arc::clone(&stop);
        let report_wake = wake.clone();
        let eligible = Arc::new(eligible);
        let thread = thread::Builder::new()
            .name("gpu-scrub".into())
            .spawn(move || {
                struct HoldOnExit<'a>(&'a PersistedGpuScrubAdapter, &'a AtomicBool);
                impl Drop for HoldOnExit<'_> {
                    fn drop(&mut self) {
                        if !self.1.load(Ordering::Acquire) {
                            self.0.recover(Err(io::Error::other(
                                "scrub thread stopped unexpectedly",
                            )));
                        }
                    }
                }
                let _hold = HoldOnExit(&adapter, &stopping);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut failed = BTreeSet::new();
                    let mut refused = BTreeSet::new();
                    let mut last_listed = None;
                    while !stopping.load(Ordering::Acquire) {
                        let (changes, mut listed) = adapter.dirty_slots_since(last_listed);
                        last_listed = Some(changes);
                        listed.retain(|slot| !failed.contains(slot));
                        if listed.is_empty() {
                            if rx.recv().is_err() {
                                return;
                            }
                            continue;
                        }
                        let Some(report) = read_scrub_report(
                            eligible.clone(), report_wake.clone(), &rx, &stopping,
                        ) else {
                            return;
                        };
                        refused.retain(|slot| !report.contains(slot));
                        for &slot in &listed {
                            if stopping.load(Ordering::Acquire) {
                                return;
                            }
                            if !report.contains(&slot) {
                                if refused.insert(slot) {
                                    let _ = writeln!(
                                        log,
                                        "rvisor-worker: GPU slot {slot:?}: the driver's report does not give it; it is not scrubbed"
                                    );
                                }
                                continue;
                            }
                            let guard = adapter.inner.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.changes != changes {
                                break;
                            }
                            if guard.unavailable().is_some() || !guard.dirty_unadopted(&slot) {
                                continue;
                            }
                            match adapter.scrub_with_guard(&slot, guard) {
                                Ok(state) if !state.is_dirty() => {}
                                result => {
                                    if let Err(err) = result {
                                        let _ = writeln!(
                                            log,
                                            "rvisor-worker: GPU slot {slot:?}: {err}"
                                        );
                                    }
                                    failed.insert(slot);
                                }
                            }
                        }
                    }
                }));
            })?;
        Ok(ScrubThread {
            stop,
            wake,
            thread: Some(thread),
        })
    }

    /// Read the current Linux host boot UUID from `/proc/sys/kernel/random/boot_id`,
    /// falling back to `"unknown-boot"` when unavailable.
    pub fn host_boot_id() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown-boot".to_owned())
    }

    /// Inspect the current [`GpuLeaseState`] of `slot`.
    pub fn slot_state(&self, slot: &GpuSlotKey) -> Option<GpuLeaseState> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&job_id) = guard.adopted_leases.get(slot) {
            return Some(GpuLeaseState::Assigned {
                job_id,
                generation: 0,
            });
        }
        guard.manager.state(slot).cloned()
    }

    /// Return all slots currently in [`GpuLeaseState::Clean`].
    pub fn assignable_slots(&self) -> Vec<GpuSlotKey> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.unavailable().is_some() {
            return Vec::new();
        }
        guard
            .manager
            .assignable_slots()
            .into_iter()
            .filter(|slot| !guard.adopted_leases.contains_key(slot))
            .collect()
    }

    /// Return all slots currently quarantined in [`GpuLeaseState::Faulted`].
    pub fn faulted_slots(&self) -> Vec<GpuSlotKey> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .manager
            .faulted_slots()
    }

    /// Return all slots currently in [`GpuLeaseState::Dirty`] (excluding slots
    /// actively leased by handed-over jobs).
    pub fn dirty_slots(&self) -> Vec<GpuSlotKey> {
        self.dirty_slots_since(None).1
    }

    pub(super) fn dirty_slots_since(&self, last_listed: Option<u64>) -> (u64, Vec<GpuSlotKey>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = Vec::new();
        if last_listed != Some(guard.changes) && guard.unavailable().is_none() {
            for slot in guard.minor_to_slots.values().flatten() {
                if guard.dirty_unadopted(slot) {
                    dirty.push(*slot);
                }
            }
        }
        (guard.changes, dirty)
    }

    /// Atomically assign `slots` to `job_id`, durably removing their clean marks before lease.
    pub fn assign_slots(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<(), ScrubManagerError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .check_acquisition(job_id)
            .map_err(|reason| ScrubManagerError::Store(CleanMarkStoreError::new(reason)))?;
        for slot in slots {
            if let Some(&owner) = guard.adopted_leases.get(slot) {
                return Err(ScrubManagerError::NotAssignable {
                    slot: *slot,
                    state: GpuLeaseState::Assigned {
                        job_id: owner,
                        generation: 0,
                    },
                });
            }
            match guard.manager.state(slot) {
                Some(GpuLeaseState::Clean { .. }) => {}
                Some(other) => {
                    return Err(ScrubManagerError::NotAssignable {
                        slot: *slot,
                        state: other.clone(),
                    });
                }
                None => return Err(ScrubManagerError::UnknownSlot(*slot)),
            }
        }
        guard.assign(slots, job_id)
    }

    /// Restore active GPU slot leases for a live job handed over during worker
    /// live self-upgrade.
    ///
    /// Prevents `slots` from being re-assigned to another job or scrubbed while
    /// the handed-over sandbox is still running. When `job_id` later exits on
    /// the green worker, [`GpuScrubAdapter::on_job_cleanup`] releases the
    /// adopted lease back to [`GpuLeaseState::Dirty`] awaiting scrub.
    pub fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        for slot in slots {
            if let Some(&owner) = guard.adopted_leases.get(slot)
                && owner != job_id
            {
                return Err(format!(
                    "GPU slot {slot:?} is already leased to {owner}, cannot adopt for {job_id}"
                ));
            }
            match guard.manager.state(slot) {
                Some(GpuLeaseState::Assigned { job_id: owner, .. }) if *owner != job_id => {
                    return Err(format!(
                        "GPU slot {slot:?} is already assigned to {owner}, cannot adopt for {job_id}"
                    ));
                }
                Some(GpuLeaseState::Faulted { reason }) => {
                    return Err(format!(
                        "GPU slot {slot:?} is faulted ({reason}), cannot adopt for {job_id}"
                    ));
                }
                Some(state @ (GpuLeaseState::Scrubbing | GpuLeaseState::HealthChecking)) => {
                    return Err(format!(
                        "GPU slot {slot:?} is in {state:?}, cannot adopt for {job_id}"
                    ));
                }
                Some(_) => {}
                None => return Err(format!("unknown GPU slot {slot:?}")),
            }
        }
        for (index, slot) in slots.iter().enumerate() {
            if guard.manager.state(slot).is_some_and(|st| st.is_clean()) {
                guard
                    .manager
                    .assign(slot, job_id)
                    .map_err(|e| e.to_string())?;
            } else if guard.manager.state(slot).is_some_and(|st| st.is_dirty()) {
                guard.adopted_leases.insert(*slot, job_id);
            }
            if index == 0 {
                guard.wake();
            }
            let entries = guard.job_slots.entry(job_id).or_default();
            if !entries.contains(slot) {
                entries.push(*slot);
            }
        }
        Ok(())
    }

    /// Scrub and health-check a single `Dirty` slot, persisting its clean mark on success.
    pub fn scrub_slot(&self, slot: &GpuSlotKey) -> Result<GpuLeaseState, ScrubManagerError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = guard.unavailable() {
            return Err(ScrubManagerError::Store(CleanMarkStoreError::new(reason)));
        }
        if let Some(&job_id) = guard.adopted_leases.get(slot) {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: GpuLeaseState::Assigned {
                    job_id,
                    generation: 0,
                },
                attempted: "begin_scrub",
            });
        }
        self.scrub_with_guard(slot, guard)
    }

    fn scrub_with_guard(
        &self,
        slot: &GpuSlotKey,
        mut guard: MutexGuard<'_, PersistedGpuScrubState>,
    ) -> Result<GpuLeaseState, ScrubManagerError> {
        guard.manager.begin_scrub(slot)?;
        drop(guard);
        let mut checks = self.checks.lock().unwrap_or_else(|e| e.into_inner());
        let result = checks.scrubber.scrub(slot);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.manager.finish_scrub(slot, result)?;
        if state != GpuLeaseState::HealthChecking {
            return Ok(state);
        }
        drop(guard);
        let health = checks.health_checker.check_health(slot);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .manager
            .finish_health_check(slot, health)
    }

    /// Scrub and health-check every currently `Dirty` slot.
    pub fn scrub_all_dirty(&self) -> Vec<(GpuSlotKey, Result<GpuLeaseState, ScrubManagerError>)> {
        let dirty = self.dirty_slots();
        let mut results = Vec::with_capacity(dirty.len());
        for slot in dirty {
            results.push((slot, self.scrub_slot(&slot)));
        }
        results
    }

    /// Release a quarantined `Faulted` slot back to `Dirty` so it can be re-scrubbed.
    pub fn reclaim_faulted_for_rescrub(&self, slot: &GpuSlotKey) -> Result<(), ScrubManagerError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let result = guard.manager.reclaim_faulted_for_rescrub(slot);
        if guard
            .manager
            .state(slot)
            .is_some_and(GpuLeaseState::is_dirty)
        {
            guard.wake();
        }
        result
    }

    /// Number of sandbox cleanup callbacks executed.
    pub fn cleanups_completed(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cleanups_completed
    }

    /// Number of worker drain notifications received.
    pub fn drains_notified(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drains_notified
    }
}

impl GpuScrubAdapter for PersistedGpuScrubAdapter {
    fn recover(&self, recovery: io::Result<HashSet<JobId>>) -> io::Result<HashSet<JobId>> {
        PersistedGpuScrubAdapter::recover(self, recovery);
        Ok(HashSet::new())
    }

    fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        self.assignable_slots().into_iter().filter(eligible).count()
    }

    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        let mut chosen: Vec<GpuSlotKey> = Vec::with_capacity(device_minors.len());
        for &minor in device_minors {
            let candidates = guard
                .minor_to_slots
                .get(&minor)
                .ok_or_else(|| format!("unknown GPU minor {minor}"))?;
            let clean_slot = candidates
                .iter()
                .find(|s| {
                    !chosen.contains(*s) && guard.manager.state(s).is_some_and(|st| st.is_clean())
                })
                .copied()
                .ok_or_else(|| {
                    format!("GPU minor {minor} has no Clean slot assignable to {job_id}")
                })?;
            chosen.push(clean_slot);
        }
        guard.assign(&chosen, job_id).map_err(|e| e.to_string())
    }

    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let needed = usize::from(count);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        if needed == 0 {
            return Ok(Vec::new());
        }
        let chosen: Vec<_> = guard
            .manager
            .assignable_slots()
            .into_iter()
            .filter(eligible)
            .take(needed)
            .collect();
        if chosen.len() < needed {
            return Err(format!(
                "only {} clean GPU slot(s) available for {job_id}, need {needed}",
                chosen.len()
            ));
        }
        guard.assign(&chosen, job_id).map_err(|e| e.to_string())?;
        Ok(chosen)
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.job_brokers.insert(job_id, broker_socket);
    }

    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        PersistedGpuScrubAdapter::adopt_leased_slots(self, job_id, slots)
    }

    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slots = guard.job_slots.remove(&job_id).unwrap_or_default();
        let mut slots_marked_dirty = 0usize;
        for slot in slots {
            if guard.adopted_leases.get(&slot) == Some(&job_id) {
                guard.adopted_leases.remove(&slot);
                slots_marked_dirty += 1;
                continue;
            }
            let res = match reason {
                GpuCleanupReason::SandboxExited => guard.manager.release_on_exit(&slot, job_id),
                GpuCleanupReason::SandboxKilled
                | GpuCleanupReason::WorkerDrain
                | GpuCleanupReason::SelfFenced => guard.manager.release_on_kill(&slot, job_id),
                GpuCleanupReason::StartupFailed => guard.manager.release_on_crash(&slot, job_id),
            };
            if let Err(err) = res {
                let _ = writeln!(
                    io::stderr(),
                    "rvisor-worker: GPU slot {slot:?} release: {err}"
                );
            }
            if guard.manager.state(&slot).is_some_and(|s| s.is_dirty()) {
                slots_marked_dirty += 1;
            }
        }
        let recovered = guard.recovered_brokers.remove(&job_id);
        if slots_marked_dirty > 0 || recovered {
            guard.wake();
        }
        let brokers_detached = usize::from(guard.job_brokers.remove(&job_id).is_some());
        guard.cleanups_completed = guard.cleanups_completed.saturating_add(1);
        GpuCleanupReport {
            job_id,
            slots_marked_dirty,
            brokers_detached,
        }
    }

    fn on_worker_drain(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.drains_notified = guard.drains_notified.saturating_add(1);
        guard
            .minor_to_slots
            .values()
            .flatten()
            .filter(|slot| {
                !guard.adopted_leases.contains_key(slot)
                    && guard.manager.state(slot).is_some_and(|st| st.is_dirty())
            })
            .count()
    }
}

pub(super) fn unfinished_cleanup(job: JobId) -> String {
    format!("earlier GPU cleanup for {job:?} has not finished")
}
