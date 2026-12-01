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
    DEFAULT_FRAME_VERSION, EXEC_PROTOCOL_VERSION, FrameHeader, MAX_EXEC_OUTPUT_BYTES,
    MAX_FRAME_PAYLOAD_LEN, WardenControlMessage as Msg, WardenExecResult, WireError,
    negotiate_protocol_version,
};

use exec::ActiveExecs;

/// Default limit on concurrently executing commands, matching `rvisor-worker`.
pub const DEFAULT_MAX_CONCURRENT_EXECS: usize = 8;

/// Default `PATH` injected when neither the agent environment nor the request sets one.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Default maximum incoming frame payload size in bytes.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * MAX_EXEC_OUTPUT_BYTES + 64;

/// Default exec timeout when the request omits `timeout_ms` (60 s).
/// Follows #1350; replace with the shared constant from `rvisor_protocol` once landed there.
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 60_000;

/// Maximum permitted exec timeout (3600 s).
/// Follows #1350; replace with the shared constant from `rvisor_protocol` once landed there.
pub const MAX_EXEC_TIMEOUT_MS: u64 = 3_600_000;

/// Matches `rvisor_warden_control::error_codes::UNEXPECTED_MESSAGE` (worker maps `-3` -> `-95`).
const CONTROL_ERR_UNEXPECTED_MESSAGE: i32 = -3;
const ERRNO_EBUSY: i32 = -16;
const READ_CHUNK_SIZE: usize = 8192;

/// Configuration for [`serve`].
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
    let writer = FrameWriter(Mutex::new(writer));
    let active = Arc::new(ActiveExecs::new());
    let in_flight = AtomicUsize::new(0);

    thread::scope(|scope| {
        let mut version: Option<u16> = None;
        let mut handles: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::new();
        let outcome = loop {
            let incoming = match read_frame(&mut reader, max_payload) {
                Ok(Some(f)) => f,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            let reply_ver = version.unwrap_or(DEFAULT_FRAME_VERSION);
            let step = match (version, incoming) {
                (
                    None,
                    Incoming::Msg(
                        hdr,
                        Msg::Hello {
                            min_protocol_version,
                            max_protocol_version,
                        },
                    ),
                ) => {
                    let negotiated =
                        negotiate_protocol_version(min_protocol_version, max_protocol_version);
                    if let Some(v) = negotiated
                        && v >= EXEC_PROTOCOL_VERSION
                    {
                        version = Some(v);
                        writer.send(
                            v,
                            hdr.correlation_id,
                            &Msg::HelloAck {
                                negotiated_protocol_version: v,
                            },
                        )
                    } else {
                        let msg = format!(
                            "unsupported protocol version range [{min_protocol_version}, {max_protocol_version}]; exec requires >= {EXEC_PROTOCOL_VERSION}"
                        );
                        let _ = writer.send_error(
                            negotiated.unwrap_or(DEFAULT_FRAME_VERSION),
                            hdr.correlation_id,
                            msg.clone(),
                        );
                        Err(AgentError::Protocol(msg))
                    }
                }
                (None, Incoming::Msg(hdr, Msg::Exec(_))) => {
                    let msg = "hello handshake required before exec".to_owned();
                    let _ =
                        writer.send_error(DEFAULT_FRAME_VERSION, hdr.correlation_id, msg.clone());
                    Err(AgentError::Protocol(msg))
                }
                (Some(v), Incoming::Msg(hdr, Msg::Exec(req))) => {
                    let corr_id = hdr.correlation_id;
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
                        writer.send_busy(v, corr_id, "too many concurrent sandbox execs")
                    } else {
                        let (cfg, w, slots, act) =
                            (&config, &writer, &in_flight, Arc::clone(&active));
                        match thread::Builder::new()
                            .name(format!("vivid-exec-{corr_id}"))
                            .spawn_scoped(scope, move || {
                                let _slot = SlotGuard(slots);
                                if let Some(res) = exec::run_exec(req, cfg, &act) {
                                    let _ = w.send(v, corr_id, &Msg::ExecResult(res));
                                }
                            }) {
                            Ok(h) => {
                                handles.push(h);
                                Ok(())
                            }
                            Err(_) => {
                                in_flight.fetch_sub(1, Ordering::Release);
                                writer.send_busy(v, corr_id, "could not start sandbox exec")
                            }
                        }
                    }
                }
                (_, Incoming::UnknownType(hdr, t)) => writer.send_error(
                    reply_ver,
                    hdr.correlation_id,
                    format!("unsupported message type {t}"),
                ),
                (_, Incoming::Msg(hdr, _)) => writer.send_error(
                    reply_ver,
                    hdr.correlation_id,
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
        outcome
    })
}

enum Incoming {
    Msg(FrameHeader, Msg),
    UnknownType(FrameHeader, u64),
}

struct SlotGuard<'a>(&'a AtomicUsize);
impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct FrameWriter<W>(Mutex<W>);
impl<W: Write> FrameWriter<W> {
    fn send(&self, ver: u16, corr_id: u64, msg: &Msg) -> Result<(), AgentError> {
        let bytes = msg
            .encode_frame_with_version(ver, corr_id)
            .map_err(|e| AgentError::Protocol(format!("failed to encode reply frame: {e}")))?;
        let mut w = self.0.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(&bytes)?;
        w.flush()?;
        Ok(())
    }

    fn send_error(&self, ver: u16, corr_id: u64, message: String) -> Result<(), AgentError> {
        let err = Msg::Error {
            code: CONTROL_ERR_UNEXPECTED_MESSAGE,
            message,
        };
        self.send(ver, corr_id, &err)
    }

    fn send_busy(&self, ver: u16, corr_id: u64, msg: &str) -> Result<(), AgentError> {
        let reply = Msg::ExecResult(WardenExecResult::Failed {
            code: ERRNO_EBUSY,
            message: msg.into(),
        });
        self.send(ver, corr_id, &reply)
    }
}

fn read_frame<R: Read>(reader: &mut R, max_payload: usize) -> Result<Option<Incoming>, AgentError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    loop {
        match reader.read(&mut hdr_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    read_exact_frame(reader, &mut hdr_buf[1..])?;
    let hdr =
        FrameHeader::decode(&hdr_buf).map_err(|e| AgentError::MalformedFrame(e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > max_payload {
        return Err(AgentError::MalformedFrame(format!(
            "frame payload length {payload_len} exceeds maximum {max_payload}"
        )));
    }
    let mut payload = Vec::with_capacity(payload_len.min(READ_CHUNK_SIZE));
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while payload.len() < payload_len {
        let want = (payload_len - payload.len()).min(chunk.len());
        read_exact_frame(reader, &mut chunk[..want])?;
        payload.extend_from_slice(&chunk[..want]);
    }
    match Msg::decode_payload(hdr.version, hdr.msg_type, &payload) {
        Ok(msg) => Ok(Some(Incoming::Msg(hdr, msg))),
        Err(WireError::InvalidDiscriminant {
            field: "warden_control.msg_type",
            value,
        }) => Ok(Some(Incoming::UnknownType(hdr, value))),
        Err(e) => Err(AgentError::MalformedFrame(e.to_string())),
    }
}

fn read_exact_frame<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<(), AgentError> {
    reader.read_exact(buf).map_err(|e| match e.kind() {
        ErrorKind::UnexpectedEof => AgentError::MalformedFrame("truncated frame".into()),
        _ => AgentError::Io(e),
    })
}
