//! Transport-neutral core of `rvisor-vivid-agent`.
//!
//! Speaks the versioned [`WardenControlMessage`] exec framing over any duplex
//! `Read + Write` byte stream so the worker can drive a Vivid microVM guest
//! agent with the same exec wire protocol it speaks to an in-process warden.

mod exec;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor_protocol::{
    DEFAULT_FRAME_VERSION, EXEC_PROTOCOL_VERSION, FRAME_MAGIC, FrameHeader, MAX_EXEC_OUTPUT_BYTES,
    MAX_FRAME_PAYLOAD_LEN, WardenControlMessage as Msg, WardenExecResult, WireError,
    negotiate_protocol_version,
};

use exec::ActiveExecs;

/// Default limit on concurrently executing commands; mirrors `crates/rvisor-worker/src/worker/exec.rs`.
pub const DEFAULT_MAX_CONCURRENT_EXECS: usize = 8;

/// Default `PATH` when neither `default_env` nor the request sets one; mirrors `crates/rvisor-warden/src/exec.rs`.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Default maximum incoming frame payload length; mirrors `crates/rvisor-warden-control/src/frame.rs`.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * MAX_EXEC_OUTPUT_BYTES + 64;

/// Default exec timeout when the request omits `timeout_ms` (60 s).
/// Follows #1350; replace with the shared constant from `rvisor_protocol` once landed there.
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 60_000;

/// Maximum permitted exec timeout (3600 s).
/// Follows #1350; replace with the shared constant from `rvisor_protocol` once landed there.
pub const MAX_EXEC_TIMEOUT_MS: u64 = 3_600_000;

/// Control error code for malformed frames and payloads; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_MALFORMED_FRAME: i32 = -1;

/// Control error code for oversized frame payloads; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_PAYLOAD_TOO_LARGE: i32 = -2;

/// Control error code for unexpected or unsupported messages; mirrors `crates/rvisor-warden-control/src/error.rs`.
pub const CONTROL_ERR_UNEXPECTED_MESSAGE: i32 = -3;

const ERRNO_EBUSY: i32 = -16;
const READ_CHUNK_SIZE: usize = 8192;

/// Configuration for [`serve`].
///
/// Each spawned child starts with a cleared environment populated from `default_env`,
/// overlaid with `WardenExec::env`, with `PATH` falling back to [`DEFAULT_PATH`] if
/// neither sets it. [`AgentConfig::default`] populates `default_env` with every valid
/// UTF-8 `(key, value)` entry from the agent process's own environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentConfig {
    pub max_concurrent_execs: usize,
    pub default_env: BTreeMap<String, String>,
    pub max_frame_payload_len: usize,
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
pub fn serve<R, W>(mut reader: R, writer: W, config: AgentConfig) -> Result<(), AgentError>
where
    R: Read,
    W: Write + Send,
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
    let writer = FrameWriter::new(writer, Arc::clone(&active));
    let in_flight = AtomicUsize::new(0);

    thread::scope(|scope| {
        let mut handles: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::new();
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
                Err(FrameReadError::PayloadTooLarge {
                    correlation_id,
                    message,
                }) => {
                    if let Some(err) = writer.poisoned_error() {
                        break Err(err);
                    }
                    let _ = writer.send_error(
                        correlation_id,
                        CONTROL_ERR_PAYLOAD_TOO_LARGE,
                        message.clone(),
                    );
                    break Err(AgentError::MalformedFrame(message));
                }
                Err(
                    FrameReadError::InvalidHeader {
                        correlation_id,
                        message,
                    }
                    | FrameReadError::Truncated {
                        correlation_id,
                        message,
                    },
                ) => {
                    if let Some(err) = writer.poisoned_error() {
                        break Err(err);
                    }
                    let _ = writer.send_error(
                        correlation_id,
                        CONTROL_ERR_MALFORMED_FRAME,
                        message.clone(),
                    );
                    break Err(AgentError::MalformedFrame(message));
                }
            };
            if let Some(err) = writer.poisoned_error() {
                break Err(err);
            }
            let step = match msg {
                Msg::Hello {
                    min_protocol_version,
                    max_protocol_version,
                } => match negotiate_protocol_version(min_protocol_version, max_protocol_version)
                    .filter(|&v| v >= EXEC_PROTOCOL_VERSION)
                {
                    Some(v) => writer.send(
                        v,
                        hdr.correlation_id,
                        &Msg::HelloAck {
                            negotiated_protocol_version: v,
                        },
                    ),
                    None => writer.send_error(
                        hdr.correlation_id,
                        CONTROL_ERR_UNEXPECTED_MESSAGE,
                        "no mutually supported protocol version".into(),
                    ),
                },
                Msg::Exec(req) => {
                    let corr_id = hdr.correlation_id;
                    let reply_ver = hdr.version;
                    let mut i = 0;
                    while i < handles.len() {
                        if handles[i].is_finished() {
                            let _ = handles.swap_remove(i).join();
                        } else {
                            i += 1;
                        }
                    }
                    let acquired = in_flight
                        .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                            (n < config.max_concurrent_execs).then_some(n + 1)
                        })
                        .is_ok();
                    if !acquired {
                        writer.send_busy(reply_ver, corr_id, "too many concurrent sandbox execs")
                    } else {
                        let (cfg, w, slots, act) =
                            (&config, &writer, &in_flight, Arc::clone(&active));
                        match thread::Builder::new()
                            .name(format!("vivid-exec-{corr_id}"))
                            .spawn_scoped(scope, move || {
                                let _slot = SlotGuard(slots);
                                if let Some(res) = exec::run_exec(req, cfg, &act) {
                                    let _ = w.send(reply_ver, corr_id, &Msg::ExecResult(res));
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
        active.shutdown_all();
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
}

struct FrameWriter<W> {
    state: Mutex<WriterState<W>>,
    active: Arc<ActiveExecs>,
}

impl<W: Write> FrameWriter<W> {
    fn new(inner: W, active: Arc<ActiveExecs>) -> Self {
        Self {
            state: Mutex::new(WriterState {
                inner,
                poisoned: None,
            }),
            active,
        }
    }

    fn poisoned_error(&self) -> Option<AgentError> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.poisoned
            .as_ref()
            .map(|(kind, msg)| AgentError::Io(io::Error::new(*kind, msg.clone())))
    }

    fn send(&self, ver: u16, corr_id: u64, msg: &Msg) -> Result<(), AgentError> {
        let bytes = msg
            .encode_frame_with_version(ver, corr_id)
            .map_err(|e| AgentError::Protocol(format!("failed to encode reply frame: {e}")))?;
        let write_err = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((kind, msg)) = &g.poisoned {
                return Err(AgentError::Io(io::Error::new(*kind, msg.clone())));
            }
            match g.inner.write_all(&bytes).and_then(|()| g.inner.flush()) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    g.poisoned = Some((err.kind(), err.to_string()));
                    err
                }
            }
        };
        self.active.shutdown_all();
        Err(AgentError::Io(write_err))
    }

    fn send_error(&self, corr_id: u64, code: i32, message: String) -> Result<(), AgentError> {
        let err = Msg::Error { code, message };
        self.send(DEFAULT_FRAME_VERSION, corr_id, &err)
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
    InvalidHeader {
        correlation_id: u64,
        message: String,
    },
    PayloadTooLarge {
        correlation_id: u64,
        message: String,
    },
    Truncated {
        correlation_id: u64,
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
                return Err(FrameReadError::Truncated {
                    correlation_id: 0,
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
            let correlation_id = u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap());
            return Err(FrameReadError::PayloadTooLarge {
                correlation_id,
                message: format!("frame payload length {len} exceeds maximum {max_payload}"),
            });
        }
        Err(source) => {
            let correlation_id = if hdr_buf[0..4] == FRAME_MAGIC {
                u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap())
            } else {
                0
            };
            return Err(FrameReadError::InvalidHeader {
                correlation_id,
                message: format!("invalid frame header: {source}"),
            });
        }
    };

    let Some(payload_len) = usize::try_from(hdr.payload_len)
        .ok()
        .filter(|&n| n <= max_payload)
    else {
        return Err(FrameReadError::PayloadTooLarge {
            correlation_id: hdr.correlation_id,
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
                return Err(FrameReadError::Truncated {
                    correlation_id: hdr.correlation_id,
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
