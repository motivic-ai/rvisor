//! Runtime graceful drain / uncordon state machine ([`DrainControl`]) and local
//! Unix-domain-socket admin server ([`DrainControlServer`]).
//!
//! Operators (or `rvisor worker drain` / `rvisor worker uncordon`) send newline-delimited
//! JSON commands over `--drain-sock <path>` (mode `0600`) to immediately mark worker
//! heartbeats/telemetry as `draining = true` and refuse new spawns with
//! `RefusalReason::Draining` while preserving running jobs, or to uncordon and resume
//! accepting new spawns.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_common::clock::{Clock, SystemClock};
use rvisor_common::json::{Map, Number, Value, as_object, opt_str, parse_str, req_str, to_string};

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::thread::{self, JoinHandle};
#[cfg(unix)]
use std::time::Duration;

const MAX_DRAIN_CMD_BYTES: usize = 8 * 1024;
#[cfg(unix)]
const DRAIN_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Immutable snapshot of the worker's drain/uncordon state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrainSnapshot {
    /// Whether the worker is currently drained (refusing new spawns).
    pub draining: bool,
    /// Optional human-readable reason for the active drain.
    pub reason: Option<String>,
    /// UTC Unix timestamp (milliseconds) of the last drain/uncordon update.
    pub updated_at_unix_ms: u64,
    /// Total number of `draining` state transitions (`false -> true` or `true -> false`).
    pub transitions: u64,
}

impl DrainSnapshot {
    /// Serializes this snapshot to a compact JSON object string.
    pub fn to_json_string(&self) -> String {
        let mut map = Map::new();
        map.insert("draining".to_owned(), Value::Bool(self.draining));
        match &self.reason {
            Some(r) => map.insert("reason".to_owned(), Value::String(r.clone())),
            None => map.insert("reason".to_owned(), Value::Null),
        };
        map.insert(
            "updated_at_unix_ms".to_owned(),
            Value::Number(Number::from(self.updated_at_unix_ms)),
        );
        map.insert(
            "transitions".to_owned(),
            Value::Number(Number::from(self.transitions)),
        );
        to_string(&Value::Object(map))
    }

    /// Parses a [`DrainSnapshot`] from a JSON object string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let val = parse_str(raw, MAX_DRAIN_CMD_BYTES).map_err(|e| e.to_string())?;
        let obj = as_object(&val).map_err(|e| e.to_string())?;
        if let Some(err_msg) = opt_str(obj, "error").map_err(|e| e.to_string())? {
            return Err(err_msg.to_owned());
        }
        let draining = rvisor_common::json::req_bool(obj, "draining").map_err(|e| e.to_string())?;
        let reason = opt_str(obj, "reason")
            .map_err(|e| e.to_string())?
            .map(str::to_owned);
        let updated_at_unix_ms =
            rvisor_common::json::req_u64(obj, "updated_at_unix_ms").map_err(|e| e.to_string())?;
        let transitions =
            rvisor_common::json::req_u64(obj, "transitions").map_err(|e| e.to_string())?;
        Ok(Self {
            draining,
            reason,
            updated_at_unix_ms,
            transitions,
        })
    }
}

/// Callback invoked whenever [`DrainControl`] transitions between draining and active states.
pub type DrainChangeHook = Arc<dyn Fn(&DrainSnapshot) + Send + Sync>;

struct DrainMeta {
    reason: Option<String>,
    updated_at_unix_ms: u64,
    transitions: u64,
    hooks: Vec<DrainChangeHook>,
}

/// Thread-safe, lock-free-read drain/uncordon controller shared between the admin
/// socket server and the worker runtime.
pub struct DrainControl {
    draining: AtomicBool,
    clock: Arc<dyn Clock>,
    meta: Mutex<DrainMeta>,
}

impl Default for DrainControl {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for DrainControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snap = self.snapshot();
        f.debug_struct("DrainControl")
            .field("draining", &snap.draining)
            .field("reason", &snap.reason)
            .field("updated_at_unix_ms", &snap.updated_at_unix_ms)
            .field("transitions", &snap.transitions)
            .finish()
    }
}

impl DrainControl {
    /// Creates a new active (non-draining) [`DrainControl`] backed by [`SystemClock`].
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    /// Creates a new active [`DrainControl`] using an injectable [`Clock`].
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            draining: AtomicBool::new(false),
            clock,
            meta: Mutex::new(DrainMeta {
                reason: None,
                updated_at_unix_ms: 0,
                transitions: 0,
                hooks: Vec::new(),
            }),
        }
    }

    /// Fast lock-free check indicating whether the worker is currently drained.
    #[inline]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Marks the worker as draining with an optional human-readable `reason`.
    ///
    /// Calling `drain` while already draining updates `reason` and timestamp without
    /// incrementing `transitions`.
    pub fn drain(&self, reason: Option<String>) -> DrainSnapshot {
        let now_ms = self.clock.now_unix_ms();
        let (snap, hooks) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let was_draining = self.draining.swap(true, Ordering::AcqRel);
            if !was_draining {
                meta.transitions = meta.transitions.saturating_add(1);
            }
            meta.reason = reason.filter(|r| !r.is_empty());
            meta.updated_at_unix_ms = now_ms;
            let snap = DrainSnapshot {
                draining: true,
                reason: meta.reason.clone(),
                updated_at_unix_ms: meta.updated_at_unix_ms,
                transitions: meta.transitions,
            };
            let hooks = if !was_draining {
                meta.hooks.clone()
            } else {
                Vec::new()
            };
            (snap, hooks)
        };
        for hook in hooks {
            hook(&snap);
        }
        snap
    }

    /// Clears the drain state so the worker resumes accepting new spawns.
    ///
    /// Calling `uncordon` while already active is a no-op that returns the current snapshot.
    pub fn uncordon(&self) -> DrainSnapshot {
        let now_ms = self.clock.now_unix_ms();
        let (snap, hooks) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let was_draining = self.draining.swap(false, Ordering::AcqRel);
            if was_draining {
                meta.transitions = meta.transitions.saturating_add(1);
                meta.reason = None;
                meta.updated_at_unix_ms = now_ms;
            }
            let snap = DrainSnapshot {
                draining: false,
                reason: meta.reason.clone(),
                updated_at_unix_ms: meta.updated_at_unix_ms,
                transitions: meta.transitions,
            };
            let hooks = if was_draining {
                meta.hooks.clone()
            } else {
                Vec::new()
            };
            (snap, hooks)
        };
        for hook in hooks {
            hook(&snap);
        }
        snap
    }

    /// Returns a consistent [`DrainSnapshot`] of the current state.
    pub fn snapshot(&self) -> DrainSnapshot {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        DrainSnapshot {
            draining: self.draining.load(Ordering::Acquire),
            reason: meta.reason.clone(),
            updated_at_unix_ms: meta.updated_at_unix_ms,
            transitions: meta.transitions,
        }
    }

    /// Registers a listener invoked outside the internal mutex whenever `draining` transitions.
    pub fn on_change<F>(&self, hook: F)
    where
        F: Fn(&DrainSnapshot) + Send + Sync + 'static,
    {
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.hooks.push(Arc::new(hook));
    }
}

/// Evaluates a single JSON drain-control command (`drain`, `uncordon`, `status`) against `control`
/// and returns the JSON response line (without trailing newline).
pub fn dispatch_drain_command(control: &DrainControl, raw_line: &str) -> String {
    match handle_drain_command_inner(control, raw_line) {
        Ok(snap) => snap.to_json_string(),
        Err(msg) => {
            let mut map = Map::new();
            map.insert("error".to_owned(), Value::String(msg));
            to_string(&Value::Object(map))
        }
    }
}

fn handle_drain_command_inner(
    control: &DrainControl,
    raw_line: &str,
) -> Result<DrainSnapshot, String> {
    let val = parse_str(raw_line.trim(), MAX_DRAIN_CMD_BYTES).map_err(|e| e.to_string())?;
    let obj = as_object(&val).map_err(|e| e.to_string())?;
    let action = req_str(obj, "action").map_err(|e| e.to_string())?;
    match action {
        "drain" => {
            let reason = opt_str(obj, "reason")
                .map_err(|e| e.to_string())?
                .map(str::to_owned);
            Ok(control.drain(reason))
        }
        "uncordon" => Ok(control.uncordon()),
        "status" => Ok(control.snapshot()),
        other => Err(format!(
            "unknown drain action {other:?} (expected \"drain\", \"uncordon\", or \"status\")"
        )),
    }
}

/// Local Unix domain socket server (`mode 0600`) exposing [`DrainControl`] over
/// newline-delimited JSON.
///
/// Shuts down cleanly, joins its accept thread, and removes the socket file on [`Drop`].
#[cfg(unix)]
pub struct DrainControlServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl fmt::Debug for DrainControlServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DrainControlServer")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl DrainControlServer {
    /// Binds a Unix domain socket at `path` (mode `0600`) and spawns a background handler thread.
    pub fn bind(path: impl Into<PathBuf>, control: Arc<DrainControl>) -> io::Result<Self> {
        let path = path.into();
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "drain control socket path must not be empty",
            ));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        if path.exists() {
            let _ = fs::remove_file(&path);
        }

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("worker-drain-ctl".into())
            .spawn(move || run_drain_accept_loop(listener, stop_loop, control))?;

        Ok(Self {
            path,
            stop,
            handle: Some(handle),
        })
    }

    /// Returns the filesystem path of the bound Unix domain socket.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for DrainControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn run_drain_accept_loop(
    listener: UnixListener,
    stop: Arc<AtomicBool>,
    control: Arc<DrainControl>,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok((mut stream, _)) = listener.accept() else {
            if stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let _ = stream.set_read_timeout(Some(DRAIN_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(DRAIN_IO_TIMEOUT));
        serve_drain_connection(&mut stream, &control);
    }
}

#[cfg(unix)]
fn serve_drain_connection(stream: &mut UnixStream, control: &DrainControl) {
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&*stream);
        let mut limited = reader.by_ref().take((MAX_DRAIN_CMD_BYTES + 1) as u64);
        match limited.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
    let resp = if line.len() > MAX_DRAIN_CMD_BYTES {
        let mut map = Map::new();
        map.insert(
            "error".to_owned(),
            Value::String("drain command exceeds maximum byte size".to_owned()),
        );
        to_string(&Value::Object(map))
    } else {
        dispatch_drain_command(control, &line)
    };
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

/// Sends a single drain-control command (`"drain"`, `"uncordon"`, or `"status"`) to a live
/// [`DrainControlServer`] Unix socket and returns the resulting [`DrainSnapshot`].
#[cfg(unix)]
pub fn send_drain_command(
    sock_path: &Path,
    action: &str,
    reason: Option<&str>,
) -> io::Result<DrainSnapshot> {
    let mut map = Map::new();
    map.insert("action".to_owned(), Value::String(action.to_owned()));
    if let Some(r) = reason {
        map.insert("reason".to_owned(), Value::String(r.to_owned()));
    }
    let payload = to_string(&Value::Object(map));

    let mut stream = UnixStream::connect(sock_path)?;
    stream.set_read_timeout(Some(DRAIN_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(DRAIN_IO_TIMEOUT))?;
    stream.write_all(payload.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut resp_line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut resp_line)?;
    DrainSnapshot::from_json_str(&resp_line)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))
}

#[cfg(test)]
#[path = "drain_control_test.rs"]
mod tests;
