#![forbid(unsafe_code)]

//! Pre-started idle `rvisor-warden` process pool (`--warden-pool-size <N>`).
//!
//! Keeps up to `N` idle warden processes already forked, executed, bound to
//! ready Unix control sockets, and connected off the worker `join` critical
//! path. Incoming `SpawnBatch` admissions acquire a ready warden in O(1)
//! without paying process startup or socket-bind latency, while a background
//! replenisher refills the pool asynchronously.
//!
//! Every pooled child process is owned by an RAII [`PrestartedWarden`] guard
//! that kills and reaps the child and unlinks its socket/exit-journal files on
//! drop unless explicitly handed off to a sandbox supervisor.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::console::{self, Console, ConsoleHub};

const POOL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POOL_CONNECT_MAX_BACKOFF: Duration = Duration::from_millis(5);
const POOL_ERROR_RETRY_BACKOFF: Duration = Duration::from_millis(200);
const POOL_IDLE_WAIT: Duration = Duration::from_millis(100);

/// Configuration for [`WardenPool`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenPoolConfig {
    /// Target number of pre-started idle wardens (`0` disables pooling).
    pub target_size: usize,
    /// Path to the `rvisor-warden` binary to pre-launch.
    pub warden_bin: PathBuf,
    /// Local content-addressed blob directory passed via `--blob-dir`.
    pub blob_dir: PathBuf,
    /// Directory where pooled Unix control sockets and exit journals are placed.
    pub socket_dir: PathBuf,
    /// Forward pooled warden stdout (guest console) to the worker's stdout.
    pub inherit_stdout: bool,
    /// Start pooled wardens with `--nic-socket`, so a job's NIC can be handed over at start.
    pub nic_socket: bool,
}

/// One pre-started idle warden already bound and connected on its control socket.
///
/// Automatically kills/reaps `child` and removes its socket/exit-journal files
/// if dropped before [`Self::into_parts`] hands ownership to a supervisor.
pub struct PrestartedWarden {
    child: Option<Child>,
    stream: Option<UnixStream>,
    socket_path: PathBuf,
    exit_journal_path: PathBuf,
    console: Option<Arc<Console>>,
}

impl PrestartedWarden {
    /// Construct a pre-started handle directly from a live child and connected stream in tests.
    #[cfg(test)]
    pub(crate) fn for_test(
        child: Child,
        stream: UnixStream,
        socket_path: PathBuf,
        exit_journal_path: PathBuf,
    ) -> Self {
        Self {
            child: Some(child),
            stream: Some(stream),
            socket_path,
            exit_journal_path,
            console: None,
        }
    }

    /// Console holding this warden's stdin and stdout pipes, if the worker keeps consoles.
    pub fn console(&self) -> Option<Arc<Console>> {
        self.console.clone()
    }

    /// Socket path bound by this pre-started warden.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Exit journal path configured for this pre-started warden.
    pub fn exit_journal_path(&self) -> &Path {
        &self.exit_journal_path
    }

    /// Check whether the underlying warden process is still alive.
    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Transfer ownership of the live child, connected control stream, and paths
    /// to a sandbox supervisor (disarms the RAII kill-on-drop guard).
    pub fn into_parts(mut self) -> (Child, UnixStream, PathBuf, PathBuf) {
        let child = self.child.take().expect("prestarted child already taken");
        let stream = self.stream.take().expect("prestarted stream already taken");
        let socket_path = std::mem::take(&mut self.socket_path);
        let exit_journal_path = std::mem::take(&mut self.exit_journal_path);
        (child, stream, socket_path, exit_journal_path)
    }

    /// Explicitly kill and reap the idle warden process and delete its files.
    pub fn kill_and_reap(&mut self) {
        self.stream = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if !self.socket_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.socket_path);
            let _ = fs::remove_file(crate::net::nic_socket_path(&self.socket_path));
        }
        if !self.exit_journal_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.exit_journal_path);
        }
    }
}

impl Drop for PrestartedWarden {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

struct PoolInner {
    ready: VecDeque<PrestartedWarden>,
    shutdown: bool,
    paused: bool,
    hits: u64,
    misses: u64,
    spawned: u64,
}

struct PoolShared {
    config: WardenPoolConfig,
    consoles: Option<Arc<ConsoleHub>>,
    /// Per-pool-incarnation nonce preventing socket/exit-journal collisions if a
    /// restarted worker reuses the same PID (e.g. PID 1 in containers).
    incarnation_nonce: u32,
    inner: Mutex<PoolInner>,
    cv: Condvar,
    shutdown: AtomicBool,
    paused: AtomicBool,
    next_seq: AtomicU64,
}

fn next_incarnation_nonce() -> u32 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(std::process::id());
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x as u32) ^ ((x >> 32) as u32)
}

/// Asynchronous pre-started idle warden pool.
pub struct WardenPool {
    shared: Arc<PoolShared>,
    replenisher: Mutex<Option<JoinHandle<()>>>,
}

impl WardenPool {
    /// Create a disabled pool (`target_size == 0`) that spawns zero threads or
    /// child processes.
    pub fn disabled() -> Self {
        let shared = Arc::new(PoolShared {
            config: WardenPoolConfig {
                target_size: 0,
                warden_bin: PathBuf::new(),
                blob_dir: PathBuf::new(),
                socket_dir: PathBuf::new(),
                inherit_stdout: false,
                nic_socket: false,
            },
            consoles: None,
            incarnation_nonce: 0,
            inner: Mutex::new(PoolInner {
                ready: VecDeque::new(),
                shutdown: true,
                paused: true,
                hits: 0,
                misses: 0,
                spawned: 0,
            }),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(true),
            paused: AtomicBool::new(true),
            next_seq: AtomicU64::new(0),
        });
        Self {
            shared,
            replenisher: Mutex::new(None),
        }
    }

    /// Start a pool maintaining up to `config.target_size` pre-started idle
    /// wardens asynchronously in a background thread.
    ///
    /// Returns immediately without waiting for any warden to launch so worker
    /// `join` is never delayed.
    pub fn start(config: WardenPoolConfig) -> io::Result<Self> {
        Self::start_with_consoles(config, None)
    }

    /// As [`Self::start`], giving each pre-started warden stdin and stdout pipes held by
    /// `consoles` so the job it is handed has a console from its first byte.
    pub fn start_with_consoles(
        config: WardenPoolConfig,
        consoles: Option<Arc<ConsoleHub>>,
    ) -> io::Result<Self> {
        if config.target_size == 0 {
            return Ok(Self::disabled());
        }
        fs::create_dir_all(&config.socket_dir)?;

        let shared = Arc::new(PoolShared {
            config,
            consoles,
            incarnation_nonce: next_incarnation_nonce(),
            inner: Mutex::new(PoolInner {
                ready: VecDeque::new(),
                shutdown: false,
                paused: false,
                hits: 0,
                misses: 0,
                spawned: 0,
            }),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            next_seq: AtomicU64::new(1),
        });

        let bg_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("warden-pool".into())
            .spawn(move || replenish_loop(bg_shared))?;

        Ok(Self {
            shared,
            replenisher: Mutex::new(Some(handle)),
        })
    }

    /// Configured target pool size.
    pub fn target_size(&self) -> usize {
        self.shared.config.target_size
    }

    /// Number of currently ready idle wardens queued in the pool.
    pub fn ready_count(&self) -> usize {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ready
            .len()
    }

    /// Cumulative pool `(hits, misses, spawned)` counters.
    pub fn stats(&self) -> (u64, u64, u64) {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.hits, g.misses, g.spawned)
    }

    /// Non-blocking O(1) acquire of a live pre-started idle warden.
    ///
    /// Discards any stale entry whose child exited prematurely, wakes the
    /// background replenisher, and returns `None` if the pool is disabled,
    /// empty, or shut down (callers fall back transparently to fresh spawn).
    pub fn try_acquire(&self) -> Option<PrestartedWarden> {
        if self.shared.config.target_size == 0 || self.shared.shutdown.load(Ordering::Acquire) {
            return None;
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.shutdown || inner.paused {
            return None;
        }
        while let Some(mut warden) = inner.ready.pop_front() {
            if warden.is_alive() {
                inner.hits = inner.hits.saturating_add(1);
                self.shared.cv.notify_all();
                return Some(warden);
            }
            // Drop dead entry cleanly and try the next queued warden.
            warden.kill_and_reap();
        }
        inner.misses = inner.misses.saturating_add(1);
        self.shared.cv.notify_all();
        None
    }

    /// Block until at least `count` pre-started wardens are ready or `timeout`
    /// elapses. Useful for benchmarks and deterministic integration tests.
    pub fn wait_until_ready(&self, count: usize, timeout: Duration) -> bool {
        let target = count.min(self.shared.config.target_size);
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if inner.ready.len() >= target {
                return true;
            }
            if inner.shutdown || inner.paused {
                return false;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (guard, _) = self
                .shared
                .cv
                .wait_timeout(inner, rem)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Drain and kill all currently queued idle wardens and stop refilling
    /// (called on self-fencing or worker drain).
    pub fn drain_and_pause(&self) {
        self.shared.paused.store(true, Ordering::Release);
        let drained: Vec<PrestartedWarden> = {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.paused = true;
            inner.ready.drain(..).collect()
        };
        self.shared.cv.notify_all();
        for mut w in drained {
            w.kill_and_reap();
        }
    }

    /// Shut down the replenisher thread and kill/reap every queued idle warden.
    ///
    /// Idempotent and invoked automatically on [`Drop`].
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.paused.store(true, Ordering::Release);
        {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.shutdown = true;
            inner.paused = true;
        }
        self.shared.cv.notify_all();

        let handle = self
            .replenisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }

        let leftover: Vec<PrestartedWarden> = {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.ready.drain(..).collect()
        };
        for mut w in leftover {
            w.kill_and_reap();
        }
    }
}

impl Drop for WardenPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn replenish_loop(shared: Arc<PoolShared>) {
    loop {
        {
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if inner.shutdown {
                    return;
                }
                if !inner.paused && inner.ready.len() < shared.config.target_size {
                    break;
                }
                let (guard, _) = shared
                    .cv
                    .wait_timeout(inner, POOL_IDLE_WAIT)
                    .unwrap_or_else(|e| e.into_inner());
                inner = guard;
            }
        }

        match launch_idle_warden(&shared) {
            Ok(Some(warden)) => {
                let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.shutdown || inner.paused || inner.ready.len() >= shared.config.target_size
                {
                    drop(inner);
                    drop(warden);
                } else {
                    inner.ready.push_back(warden);
                    inner.spawned = inner.spawned.saturating_add(1);
                    shared.cv.notify_all();
                }
            }
            Ok(None) => {
                // Shutdown or pause interrupted launch cleanly.
                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }
            }
            Err(_) => {
                // Back off briefly if warden binary is unavailable or transient spawn error occurs.
                let inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.shutdown {
                    return;
                }
                let _ = shared
                    .cv
                    .wait_timeout(inner, POOL_ERROR_RETRY_BACKOFF)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

fn launch_idle_warden(shared: &PoolShared) -> io::Result<Option<PrestartedWarden>> {
    if shared.shutdown.load(Ordering::Acquire) || shared.paused.load(Ordering::Acquire) {
        return Ok(None);
    }
    let seq = shared.next_seq.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nonce = shared.incarnation_nonce;
    let socket_path = shared
        .config
        .socket_dir
        .join(format!("p-{pid:x}-{nonce:08x}-{seq:x}.sock"));
    let exit_journal_path = shared
        .config
        .socket_dir
        .join(format!("p-{pid:x}-{nonce:08x}-{seq:x}.exit"));

    let _ = fs::remove_file(&socket_path);
    let _ = fs::remove_file(&exit_journal_path);

    let mut child = Command::new(&shared.config.warden_bin)
        .args(crate::net::warden_nic_args(
            shared.config.nic_socket,
            &socket_path,
        ))
        .arg("--control-socket")
        .arg(&socket_path)
        .arg("--blob-dir")
        .arg(&shared.config.blob_dir)
        .arg("--exit-journal")
        .arg(&exit_journal_path)
        .stdin(console::warden_stdin(shared.consoles.as_ref()))
        .stdout(console::warden_stdout(
            shared.consoles.as_ref(),
            shared.config.inherit_stdout,
        ))
        .stderr(Stdio::null())
        .spawn()?;
    let console = shared.consoles.as_ref().map(|hub| {
        let console = Console::new();
        hub.adopt(&mut child, &console);
        console
    });

    let start = Instant::now();
    let mut backoff = Duration::from_micros(250);
    loop {
        if shared.shutdown.load(Ordering::Acquire) || shared.paused.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&socket_path);
            let _ = fs::remove_file(&exit_journal_path);
            return Ok(None);
        }
        match UnixStream::connect(&socket_path) {
            Ok(stream) => {
                return Ok(Some(PrestartedWarden {
                    child: Some(child),
                    stream: Some(stream),
                    socket_path,
                    exit_journal_path,
                    console,
                }));
            }
            Err(err) => {
                if let Ok(Some(_)) = child.try_wait() {
                    let _ = fs::remove_file(&socket_path);
                    let _ = fs::remove_file(&exit_journal_path);
                    return Err(io::Error::other(
                        "pooled warden exited before binding socket",
                    ));
                }
                if start.elapsed() >= POOL_CONNECT_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(&socket_path);
                    let _ = fs::remove_file(&exit_journal_path);
                    return Err(err);
                }
                thread::sleep(backoff);
                backoff = (backoff * 2).min(POOL_CONNECT_MAX_BACKOFF);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_pool_returns_none_and_spawns_nothing() {
        let pool = WardenPool::disabled();
        assert_eq!(pool.target_size(), 0);
        assert_eq!(pool.ready_count(), 0);
        assert!(pool.try_acquire().is_none());
        assert_eq!(pool.stats(), (0, 0, 0));
    }

    #[test]
    fn incarnation_nonce_is_distinct_across_pools_on_same_pid() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let n = next_incarnation_nonce();
            assert!(
                seen.insert(n),
                "expected unique incarnation nonce per pool start to avoid PID-reuse filename collisions"
            );
        }
    }
}
