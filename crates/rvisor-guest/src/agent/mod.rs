//! Transport-neutral core of `rvisor-vivid-agent`.
//!
//! Speaks the versioned [`WardenControlMessage`] exec framing over any duplex
//! `Read + Write` byte stream so the worker can drive a Vivid microVM guest
//! agent with the same exec wire protocol it speaks to an in-process warden.
//!
//! Around a pause the host asks first ([`Msg::Quiesce`]): the agent flushes the guest, answers
//! [`Msg::Quiesced`] and then writes nothing until the host ends it ([`Msg::Lifecycle`]): the
//! machine runs on, or it was restored as itself or as a clone. Only a restore sets the clock
//! and is counted for the guest's programs, and after it a command the host before it started
//! runs on and answers nobody. [`Client`] is the host's end of all of it.

mod exec;
mod exec_handle;
mod fs;
mod lifecycle;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    BINARY_VERSION_TAG, FRAME_MAGIC, FrameHeader, LifecycleEvent, MAX_EXEC_OUTPUT_BYTES,
    MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION, WardenControlMessage as Msg, WardenExecResult,
    WireError, negotiate_protocol_version,
};

use exec::ActiveExecs;
use exec_handle::{ExecDispatch, ManagedExecManager, reap_finished};
pub use lifecycle::{Guest, LinuxGuest};
pub use rvisor_protocol::vivid_agent::{AgentInfo, Client, ClientError};

/// Default limit on concurrently executing commands; mirrors `crates/rvisor-worker/src/worker/exec.rs`.
pub const DEFAULT_MAX_CONCURRENT_EXECS: usize = 8;

/// Default `PATH` when neither `default_env` nor the request sets one; mirrors `crates/rvisor-warden/src/exec.rs`.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Default maximum incoming frame payload length; mirrors `crates/rvisor-warden-control/src/frame.rs`.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * MAX_EXEC_OUTPUT_BYTES + 64;

/// Control error code for malformed frames and payloads; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_MALFORMED_FRAME: i32 = -1;

/// Control error code for oversized frame payloads; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_PAYLOAD_TOO_LARGE: i32 = -2;

/// Control error code for unexpected or unsupported messages; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_UNEXPECTED_MESSAGE: i32 = -3;

/// Control error code for a request the agent's state does not allow; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_INVALID_STATE: i32 = -4;

const ERRNO_EBUSY: i32 = -16;
const READ_CHUNK_SIZE: usize = 8192;

/// Open a guest device or Unix stream socket and serve the agent protocol.
pub fn serve_channel(
    path: &std::path::Path,
    config: AgentConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs::{File, OpenOptions};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    use rustix::io::Errno;
    use rustix::termios::{InputModes, OptionalActions, tcgetattr, tcsetattr};

    let kind = path.metadata()?.file_type();
    let file = if kind.is_socket() {
        File::from(OwnedFd::from(UnixStream::connect(path)?))
    } else if kind.is_char_device() {
        // The path can change between the check and the open: serve only what was opened.
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err("not a character device or a socket".into());
        }
        file
    } else {
        return Err("not a character device or a socket".into());
    };
    match tcgetattr(&file) {
        Ok(mut attrs) => {
            attrs.make_raw();
            attrs
                .input_modes
                .remove(InputModes::IXOFF | InputModes::IXANY);
            tcsetattr(&file, OptionalActions::Now, &attrs)?;
        }
        Err(Errno::NOTTY) => {}
        Err(err) => return Err(err.into()),
    }
    let writer = file.try_clone()?;
    writeln!(io::stderr(), "serving on {}", path.display())?;
    Ok(serve(file, writer, config)?)
}

/// Configuration for [`serve`].
///
/// Each spawned child starts with a cleared environment populated from `default_env`,
/// overlaid with `WardenExec::env`, with `PATH` falling back to [`DEFAULT_PATH`] if
/// neither sets it. [`AgentConfig::default`] populates `default_env` with every valid
/// UTF-8 `(key, value)` entry from the agent process's own environment.
///
/// `events_path`, when set, is where the agent keeps the count of the lifecycle events the host
/// has announced, in the format of `<guest_dir>/events`. [`AgentConfig::default`] leaves it
/// unset; the binary sets it.
///
/// `fs_root`, when set, confines direct filesystem operations (`FsRequest`) inside that directory
/// (used in tests; `None` operates on the guest `/` filesystem).
///
/// `maintenance_path`, when set, is where `NotifyMaintenance` writes the active maintenance
/// notice (`<id> <kind> <grace_ms>[ <reason>]\n`). [`AgentConfig::default`] leaves it unset;
/// the binary sets it to `/run/rvisor/maintenance`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentConfig {
    pub max_concurrent_execs: usize,
    pub default_env: BTreeMap<String, String>,
    pub max_frame_payload_len: usize,
    pub events_path: Option<PathBuf>,
    pub fs_root: Option<PathBuf>,
    pub maintenance_path: Option<PathBuf>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        let default_env = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Self {
            max_concurrent_execs: DEFAULT_MAX_CONCURRENT_EXECS,
            default_env,
            max_frame_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            events_path: None,
            fs_root: None,
            maintenance_path: None,
        }
    }
}

/// Errors returned by [`serve`].
#[derive(Debug)]
pub enum AgentError {
    InvalidConfig(&'static str),
    Io(io::Error),
    MalformedFrame(String),
    Protocol(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(m) => write!(f, "invalid agent config: {m}"),
            Self::Io(e) => write!(f, "agent stream I/O error: {e}"),
            Self::MalformedFrame(m) => write!(f, "malformed control frame: {m}"),
            Self::Protocol(m) => write!(f, "control protocol error: {m}"),
        }
    }
}

impl Error for AgentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for AgentError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Serve one Vivid guest agent session over `reader` and `writer` until the peer closes.
pub fn serve<R, W>(reader: R, writer: W, config: AgentConfig) -> Result<(), AgentError>
where
    R: Read,
    W: Write + Send,
{
    serve_on(reader, writer, config, &LinuxGuest)
}

/// [`serve`], with the guest the agent acts on named by the caller.
pub fn serve_on<R, W, G>(
    mut reader: R,
    writer: W,
    config: AgentConfig,
    guest: &G,
) -> Result<(), AgentError>
where
    R: Read,
    W: Write + Send,
    G: Guest + ?Sized,
{
    if config.max_concurrent_execs == 0 {
        return Err(AgentError::InvalidConfig(
            "max_concurrent_execs must be at least 1",
        ));
    }
    let max_payload = config
        .max_frame_payload_len
        .min(MAX_FRAME_PAYLOAD_LEN as usize);
    let active = Arc::new(ActiveExecs::new());
    let in_flight = Arc::new(AtomicUsize::new(0));
    let active_streams = AtomicUsize::new(0);
    let managed = Arc::new(ManagedExecManager::new(
        config.max_concurrent_execs,
        Arc::clone(&in_flight),
    ));
    let writer = FrameWriter::new(writer, Arc::clone(&active), Arc::clone(&managed));
    let mut introduced = false;
    // The operation the guest is quiesced for, the last restore applications were told of, and
    // the last one applied in full.
    let mut quiesced = None;
    let mut counted = 0;
    let mut restored = 0;
    let mut events = lifecycle::Counters::default();

    thread::scope(|scope| {
        let mut handles: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::new();
        let exec_dispatch = ExecDispatch {
            config: &config,
            writer: &writer,
            manager: &managed,
            active_streams: &active_streams,
            scope,
        };
        let mut fs_mgr = fs::FsManager::new(config.fs_root.clone());
        let outcome = loop {
            let (hdr, msg) = match read_frame(&mut reader, max_payload) {
                Ok(Some(frame)) => frame,
                Ok(None) => break Ok(()),
                Err(FrameReadError::Io(e)) => break Err(AgentError::Io(e)),
                Err(FrameReadError::InvalidPayload {
                    correlation_id,
                    message,
                }) => {
                    if let Err(err) =
                        writer.send_error(correlation_id, CONTROL_ERR_MALFORMED_FRAME, message)
                    {
                        break Err(err);
                    }
                    continue;
                }
                Err(FrameReadError::Fatal {
                    correlation_id,
                    code,
                    message,
                }) => {
                    if let Some(err) = writer.poisoned_error() {
                        break Err(err);
                    }
                    let _ = writer.send_error(correlation_id, code, message.clone());
                    break Err(AgentError::MalformedFrame(message));
                }
            };
            if let Some(err) = writer.poisoned_error() {
                break Err(err);
            }
            let step = match msg {
                Msg::Lifecycle {
                    event: LifecycleEvent::Continued,
                    operation_id,
                    ..
                } => {
                    // Only the quiesce it names: a release that is late leaves a later one be.
                    if quiesced == Some(operation_id) {
                        quiesced = None;
                        writer.set_quiesced(false);
                    }
                    writer.send(hdr.version, hdr.correlation_id, &Msg::LifecycleAck)
                }
                Msg::Lifecycle { operation_id, .. } if restored == operation_id => {
                    writer.send(hdr.version, hdr.correlation_id, &Msg::LifecycleAck)
                }
                Msg::Lifecycle {
                    event,
                    operation_id,
                    wall_time_unix_ns,
                } => {
                    // A restore replaced the machine, whatever it was quiesced for, and the host
                    // with it: a command from before it answers nobody.
                    quiesced = None;
                    writer.set_restore(operation_id);
                    fs_mgr.detach_all_watches();
                    // A repeat does again only what failed, and is acknowledged once all of it
                    // has been done.
                    let clock = guest.set_wall_clock(wall_time_unix_ns);
                    let told = if counted == operation_id {
                        Ok(())
                    } else {
                        events.record(event, config.events_path.as_deref())
                    };
                    if told.is_ok() {
                        counted = operation_id;
                    }
                    if clock.is_ok() && told.is_ok() {
                        restored = operation_id;
                    }
                    match clock
                        .map_err(|e| format!("wall clock: {e}"))
                        .and(told.map_err(|e| format!("events file: {e}")))
                    {
                        Ok(()) => writer.send(hdr.version, hdr.correlation_id, &Msg::LifecycleAck),
                        Err(why) => writer.send_error(
                            hdr.correlation_id,
                            CONTROL_ERR_INVALID_STATE,
                            format!("lifecycle event not fully applied: {why}"),
                        ),
                    }
                }
                Msg::Quiesce { operation_id, .. } if quiesced == Some(operation_id) => {
                    writer.send(hdr.version, hdr.correlation_id, &Msg::Quiesced)
                }
                // The host believes the stream is silent; only a lifecycle event ends that.
                _ if quiesced.is_some() => writer.send_error(
                    hdr.correlation_id,
                    CONTROL_ERR_INVALID_STATE,
                    "quiesced: the next message must be Lifecycle".into(),
                ),
                Msg::Quiesce {
                    operation_id,
                    timeout_ms,
                } => {
                    // Both running exec slots and active stream pumps are tracked until their last
                    // frame is written, so zero in both means nothing is still on its way to the host.
                    let refusal = if in_flight.load(Ordering::Acquire) > 0 {
                        Some("an exec is running".to_owned())
                    } else if active_streams.load(Ordering::Acquire) > 0 {
                        Some("an exec stream is active".to_owned())
                    } else {
                        let (done, flushed) = mpsc::channel();
                        thread::Builder::new()
                            .name("vivid-quiesce".into())
                            .spawn_scoped(scope, move || {
                                guest.flush();
                                let _ = done.send(());
                            })
                            .map_err(|e| format!("could not start the flush: {e}"))
                            .and_then(|_| {
                                flushed
                                    .recv_timeout(Duration::from_millis(timeout_ms))
                                    .map_err(|_| {
                                        format!("the flush did not finish in {timeout_ms} ms")
                                    })
                            })
                            .err()
                    };
                    match refusal {
                        None => {
                            quiesced = Some(operation_id);
                            writer.send_quiesced(hdr.version, hdr.correlation_id)
                        }
                        Some(why) => writer.send_error(
                            hdr.correlation_id,
                            CONTROL_ERR_INVALID_STATE,
                            format!("quiesce refused: {why}"),
                        ),
                    }
                }
                Msg::Hello {
                    min_protocol_version,
                    max_protocol_version,
                } => match negotiate_protocol_version(min_protocol_version, max_protocol_version)
                    .filter(|&v| v >= PROTOCOL_VERSION)
                {
                    Some(v) => writer
                        .send(
                            v,
                            hdr.correlation_id,
                            &Msg::HelloAck {
                                negotiated_protocol_version: v,
                            },
                        )
                        .and_then(|()| {
                            if std::mem::replace(&mut introduced, true) {
                                return Ok(());
                            }
                            let about = Msg::AgentInfo {
                                agent_version: BINARY_VERSION_TAG.to_owned(),
                                guest_os: std::env::consts::OS.to_owned(),
                                guest_arch: std::env::consts::ARCH.to_owned(),
                            };
                            writer.send(v, 0, &about)
                        }),
                    None => writer.send_error(
                        hdr.correlation_id,
                        CONTROL_ERR_UNEXPECTED_MESSAGE,
                        "no mutually supported protocol version".into(),
                    ),
                },
                Msg::Exec(req) => {
                    let corr_id = hdr.correlation_id;
                    let reply_ver = hdr.version;
                    reap_finished(&mut handles);
                    let acquired = in_flight
                        .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                            (n < config.max_concurrent_execs).then_some(n + 1)
                        })
                        .is_ok();
                    if !acquired {
                        writer.send_busy(reply_ver, corr_id, "too many concurrent sandbox execs")
                    } else {
                        let (cfg, w, slots, act) =
                            (&config, &writer, in_flight.as_ref(), Arc::clone(&active));
                        let asked_in = writer.restore();
                        match thread::Builder::new()
                            .name(format!("vivid-exec-{corr_id}"))
                            .spawn_scoped(scope, move || {
                                let _slot = SlotGuard(slots);
                                if let Some(res) = exec::run_exec(req, cfg, &act) {
                                    let done = Msg::ExecResult(res);
                                    let _ =
                                        w.send_asked_in(Some(asked_in), reply_ver, corr_id, &done);
                                }
                            }) {
                            Ok(h) => {
                                handles.push(h);
                                Ok(())
                            }
                            Err(_) => {
                                in_flight.fetch_sub(1, Ordering::Release);
                                writer.send_busy(reply_ver, corr_id, "could not start sandbox exec")
                            }
                        }
                    }
                }
                Msg::ExecStart(req) => exec_dispatch.handle_start(hdr, req, &mut handles),
                Msg::ExecPoll { exec_id } => exec_dispatch.handle_poll(hdr, exec_id),
                Msg::ExecOutput {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    max_bytes,
                } => exec_dispatch.handle_output(
                    hdr,
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    max_bytes,
                ),
                Msg::ExecKill { exec_id, signo } => exec_dispatch.handle_kill(hdr, exec_id, signo),
                Msg::ExecSubscribe {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                } => exec_dispatch.handle_subscribe(
                    hdr,
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    &mut handles,
                ),
                Msg::NotifyMaintenance(notice) => {
                    match fs::write_maintenance_notice(config.maintenance_path.as_deref(), &notice)
                    {
                        Ok(()) => {
                            writer.send(hdr.version, hdr.correlation_id, &Msg::NotifyMaintenanceAck)
                        }
                        Err(e) => writer.send_error(hdr.correlation_id, e.code, e.message),
                    }
                }
                Msg::FsRequest(req) => {
                    fs_mgr.handle_request(req, hdr.version, hdr.correlation_id, &writer, scope)
                }
                Msg::FsWriteChunk {
                    stream_id,
                    data,
                    finish,
                } => fs_mgr.handle_write_chunk(
                    stream_id,
                    data,
                    finish,
                    hdr.version,
                    hdr.correlation_id,
                    &writer,
                ),
                Msg::FsWriteAbort { stream_id } => {
                    fs_mgr.handle_write_abort(stream_id, hdr.version, hdr.correlation_id, &writer)
                }
                Msg::FsWatchClose { watch_id } => {
                    fs_mgr.handle_watch_close(watch_id, hdr.version, hdr.correlation_id, &writer)
                }
                _ => writer.send_error(
                    hdr.correlation_id,
                    CONTROL_ERR_UNEXPECTED_MESSAGE,
                    "unsupported control message".into(),
                ),
            };
            if let Err(err) = step {
                break Err(err);
            }
        };
        writer.close();
        fs_mgr.shutdown();
        active.shutdown_all();
        managed.shutdown_all();
        for h in handles {
            let _ = h.join();
        }
        match outcome {
            Ok(()) => match writer.poisoned_error() {
                Some(err) => Err(err),
                None => Ok(()),
            },
            Err(err) => Err(err),
        }
    })
}

struct SlotGuard<'a>(&'a AtomicUsize);
impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct WriterState<W> {
    inner: W,
    poisoned: Option<(ErrorKind, String)>,
    closing: bool,
    quiesced: bool,
    /// The restore the host last announced; zero before any.
    restore: u64,
}

struct FrameWriter<W> {
    state: Mutex<WriterState<W>>,
    active: Arc<ActiveExecs>,
    managed: Arc<ManagedExecManager>,
}

impl<W: Write> FrameWriter<W> {
    fn new(inner: W, active: Arc<ActiveExecs>, managed: Arc<ManagedExecManager>) -> Self {
        Self {
            state: Mutex::new(WriterState {
                inner,
                poisoned: None,
                closing: false,
                quiesced: false,
                restore: 0,
            }),
            active,
            managed,
        }
    }

    fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closing = true;
    }

    fn set_quiesced(&self, val: bool) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiesced = val;
    }

    fn restore(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).restore
    }

    fn set_restore(&self, operation_id: u64) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.restore = operation_id;
        g.quiesced = false;
    }

    /// Atomically write [`Msg::Quiesced`] and latch `quiesced = true` under the writer lock so
    /// no unsolicited background frame (such as `FsWatchEvent`) can follow `Quiesced`.
    fn send_quiesced(&self, ver: u16, corr_id: u64) -> Result<(), AgentError> {
        let bytes = Msg::Quiesced
            .encode_frame_with_version(ver, corr_id)
            .map_err(|e| AgentError::Protocol(format!("failed to encode reply frame: {e}")))?;
        let write_err = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((kind, msg)) = &g.poisoned {
                return Err(AgentError::Io(io::Error::new(*kind, msg.clone())));
            }
            match g.inner.write_all(&bytes).and_then(|()| g.inner.flush()) {
                Ok(()) => {
                    g.quiesced = true;
                    return Ok(());
                }
                Err(err) => {
                    g.poisoned = Some((err.kind(), err.to_string()));
                    err
                }
            }
        };
        self.active.shutdown_all();
        self.managed.cancel_all();
        Err(AgentError::Io(write_err))
    }

    fn poisoned_error(&self) -> Option<AgentError> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.poisoned
            .as_ref()
            .map(|(kind, msg)| AgentError::Io(io::Error::new(*kind, msg.clone())))
    }

    fn send(&self, ver: u16, corr_id: u64, msg: &Msg) -> Result<(), AgentError> {
        self.send_asked_in(None, ver, corr_id, msg)
    }

    /// [`send`](Self::send), or nothing when the request was made under restore `asked_in`
    /// and the host has announced another since. Decided under the lock that orders the
    /// frames, so nothing of the old host's follows the acknowledgement of the restore.
    fn send_asked_in(
        &self,
        asked_in: Option<u64>,
        ver: u16,
        corr_id: u64,
        msg: &Msg,
    ) -> Result<(), AgentError> {
        let bytes = msg
            .encode_frame_with_version(ver, corr_id)
            .map_err(|e| AgentError::Protocol(format!("failed to encode reply frame: {e}")))?;
        let unsolicited = corr_id == 0 && asked_in.is_some();
        let write_err = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((kind, msg)) = &g.poisoned {
                return Err(AgentError::Io(io::Error::new(*kind, msg.clone())));
            }
            if g.closing {
                return Ok(());
            }
            if asked_in.is_some_and(|restore| restore != g.restore) {
                return Ok(());
            }
            if unsolicited && g.quiesced {
                return Ok(());
            }
            match g.inner.write_all(&bytes).and_then(|()| g.inner.flush()) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if unsolicited
                        && matches!(
                            err.kind(),
                            ErrorKind::BrokenPipe
                                | ErrorKind::ConnectionReset
                                | ErrorKind::UnexpectedEof
                        )
                    {
                        return Err(AgentError::Io(err));
                    }
                    g.poisoned = Some((err.kind(), err.to_string()));
                    err
                }
            }
        };
        self.active.shutdown_all();
        self.managed.cancel_all();
        Err(AgentError::Io(write_err))
    }

    fn send_error(&self, corr_id: u64, code: i32, message: String) -> Result<(), AgentError> {
        let err = Msg::Error { code, message };
        self.send(PROTOCOL_VERSION, corr_id, &err)
    }

    fn send_busy(&self, ver: u16, corr_id: u64, msg: &str) -> Result<(), AgentError> {
        let reply = Msg::ExecResult(WardenExecResult::Failed {
            code: ERRNO_EBUSY,
            message: msg.into(),
        });
        self.send(ver, corr_id, &reply)
    }
}

enum FrameReadError {
    Fatal {
        correlation_id: u64,
        code: i32,
        message: String,
    },
    InvalidPayload {
        correlation_id: u64,
        message: String,
    },
    Io(io::Error),
}

fn read_frame<R: Read>(
    reader: &mut R,
    max_payload: usize,
) -> Result<Option<(FrameHeader, Msg)>, FrameReadError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < FrameHeader::WIRE_LEN {
        match reader.read(&mut hdr_buf[read_so_far..]) {
            Ok(0) if read_so_far == 0 => return Ok(None),
            Ok(0) => {
                return Err(FrameReadError::Fatal {
                    correlation_id: 0,
                    code: CONTROL_ERR_MALFORMED_FRAME,
                    message: format!(
                        "truncated frame: expected {} bytes, got {read_so_far}",
                        FrameHeader::WIRE_LEN
                    ),
                });
            }
            Ok(n) => read_so_far += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(FrameReadError::Io(e)),
        }
    }

    let hdr = match FrameHeader::decode(&hdr_buf) {
        Ok(h) => h,
        Err(WireError::FrameTooLarge { len, .. }) => {
            // `FrameHeader` wire layout: magic [0..4], version [4..6], flags [6..8],
            // payload_len [8..12], correlation_id [12..20] (u64 LE).
            let correlation_id = u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap());
            return Err(FrameReadError::Fatal {
                correlation_id,
                code: CONTROL_ERR_PAYLOAD_TOO_LARGE,
                message: format!("frame payload length {len} exceeds maximum {max_payload}"),
            });
        }
        Err(source) => {
            let correlation_id = if hdr_buf[0..4] == FRAME_MAGIC {
                u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap())
            } else {
                0
            };
            return Err(FrameReadError::Fatal {
                correlation_id,
                code: CONTROL_ERR_MALFORMED_FRAME,
                message: format!("invalid frame header: {source}"),
            });
        }
    };

    let Some(payload_len) = usize::try_from(hdr.payload_len)
        .ok()
        .filter(|&n| n <= max_payload)
    else {
        return Err(FrameReadError::Fatal {
            correlation_id: hdr.correlation_id,
            code: CONTROL_ERR_PAYLOAD_TOO_LARGE,
            message: format!(
                "frame payload length {} exceeds maximum {max_payload}",
                hdr.payload_len
            ),
        });
    };

    let mut payload = Vec::with_capacity(payload_len.min(READ_CHUNK_SIZE));
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while payload.len() < payload_len {
        let want = (payload_len - payload.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => {
                return Err(FrameReadError::Fatal {
                    correlation_id: hdr.correlation_id,
                    code: CONTROL_ERR_MALFORMED_FRAME,
                    message: format!(
                        "truncated frame: expected {} bytes, got {}",
                        FrameHeader::WIRE_LEN + payload_len,
                        FrameHeader::WIRE_LEN + payload.len()
                    ),
                });
            }
            Ok(n) => payload.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(FrameReadError::Io(e)),
        }
    }

    match Msg::decode_payload(hdr.version, hdr.msg_type, &payload) {
        Ok(msg) => Ok(Some((hdr, msg))),
        Err(source) => Err(FrameReadError::InvalidPayload {
            correlation_id: hdr.correlation_id,
            message: format!("invalid frame payload: {source}"),
        }),
    }
}
