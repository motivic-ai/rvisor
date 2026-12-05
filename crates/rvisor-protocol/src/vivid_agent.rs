//! Host-side client for the Vivid guest agent control protocol (`rvisor-vivid-agent`).
//!
//! Speaks [`RuntimeControlMessage`] frames over any duplex `Read + Write` byte stream.

use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::time::Duration;

use crate::{
    FrameHeader, LifecycleEvent, MAX_EXEC_OUTPUT_BYTES, PROTOCOL_VERSION,
    RuntimeControlMessage as Msg, RuntimeExec, RuntimeExecResult,
};

/// Default maximum incoming frame payload length for guest-agent frames.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * MAX_EXEC_OUTPUT_BYTES + 64;

const READ_CHUNK_SIZE: usize = 8192;

/// What an agent says about itself after `hello`. An agent built before the message says
/// nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentInfo {
    pub agent_version: String,
    pub guest_os: String,
    pub guest_arch: String,
}

/// Errors returned by [`Client`].
#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    /// The agent answered the request with `Error`.
    Refused {
        code: i32,
        message: String,
    },
    /// The stream carried something the exchange does not allow.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "agent stream I/O error: {e}"),
            Self::Refused { code, message } => write!(f, "agent refused ({code}): {message}"),
            Self::Protocol(m) => write!(f, "agent protocol error: {m}"),
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// One agent session from the host's end of the byte stream.
///
/// [`exec`](Self::exec), [`quiesce`](Self::quiesce), [`release`](Self::release) and
/// [`notify`](Self::notify) each send one request and read its answer, so they need the stream
/// to themselves; [`send`](Self::send) and [`recv`](Self::recv) are the frames underneath for
/// a caller that keeps several execs in flight. A read waits as long as the stream does:
/// bound it with the stream's own timeout. A call passes over every frame that is not its
/// answer: the late answer to a request that timed out, and, on the stream of a restored
/// machine, what the agent wrote for the host before it. The agent stops writing that once
/// it has acknowledged the restore ([`notify`](Self::notify)).
pub struct Client<R, W> {
    reader: R,
    writer: W,
    version: u16,
    next_id: u64,
    agent_info: Option<AgentInfo>,
}

impl<R: Read, W: Write> Client<R, W> {
    /// Say `hello`. The agent must speak exactly [`PROTOCOL_VERSION`]. This returns on its
    /// acknowledgement and does not wait for the agent to say what it is: see
    /// [`agent_info`](Self::agent_info).
    pub fn hello(reader: R, writer: W) -> Result<Self, ClientError> {
        let mut client = Self::attach(reader, writer, PROTOCOL_VERSION, 1);
        let ack = client.request(&Msg::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        })?;
        match ack {
            Msg::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            } => Ok(client),
            other => Err(unexpected("HelloAck at this build's version", &other)),
        }
    }

    /// A client for a session whose agent has already answered `hello`: the new stream of a
    /// restored or cloned machine. The agent does not introduce itself twice.
    ///
    /// Announce the restore first ([`notify`](Self::notify)). The host before the save may
    /// have left commands running, and the agent answers them on this stream, under that
    /// host's ids, until it has acknowledged the restore and never after. `first_id` is the
    /// correlation id of that first request and must not be zero: pass one the old host
    /// cannot have used, such as the restore's operation id, or an old answer written before
    /// the acknowledgement can be taken for it. Later requests may reuse any id.
    pub fn attach(reader: R, writer: W, protocol_version: u16, first_id: u64) -> Self {
        Self {
            reader,
            writer,
            version: protocol_version,
            next_id: first_id,
            agent_info: None,
        }
    }

    /// What the agent has said about itself, once a read has come across it. An agent sends
    /// it right after its `hello` acknowledgement, so the first answer read after `hello`
    /// brings it; an agent built before the message never does.
    pub fn agent_info(&self) -> Option<&AgentInfo> {
        self.agent_info.as_ref()
    }

    /// Send one frame under a new correlation id and return the id.
    pub fn send(&mut self, msg: &Msg) -> Result<u64, ClientError> {
        let id = self.next_id;
        // Zero is the agent's, for what it sends unasked.
        self.next_id = id.wrapping_add(1).max(1);
        let frame = msg
            .encode_frame_with_version(self.version, id)
            .map_err(|e| ClientError::Protocol(format!("request does not encode: {e}")))?;
        self.writer.write_all(&frame)?;
        self.writer.flush()?;
        Ok(id)
    }

    /// Read the agent's next frame: its correlation id and the message. The agent's
    /// introduction is kept for [`agent_info`](Self::agent_info) and not returned.
    pub fn recv(&mut self) -> Result<(u64, Msg), ClientError> {
        loop {
            match read_frame(&mut self.reader, DEFAULT_MAX_FRAME_PAYLOAD_LEN)? {
                Some((hdr, msg)) => match (hdr.correlation_id, msg) {
                    (
                        0,
                        Msg::AgentInfo {
                            agent_version,
                            guest_os,
                            guest_arch,
                        },
                    ) => {
                        self.agent_info = Some(AgentInfo {
                            agent_version,
                            guest_os,
                            guest_arch,
                        });
                    }
                    frame => return Ok(frame),
                },
                None => return Err(ClientError::Io(ErrorKind::UnexpectedEof.into())),
            }
        }
    }

    /// Run one command in the guest and wait for its result.
    pub fn exec(&mut self, req: RuntimeExec) -> Result<RuntimeExecResult, ClientError> {
        match self.request(&Msg::Exec(req))? {
            Msg::ExecResult(result) => Ok(result),
            other => Err(unexpected("ExecResult", &other)),
        }
    }

    /// Ask the agent to flush the guest before a pause, allowing it `timeout`.
    /// `operation_id` is the caller's name for the snapshot it is taking: not zero, and never
    /// used again on this machine or one restored from it. On `Ok` the acknowledgement has
    /// been read, it was the last thing the agent wrote, and the agent writes nothing more
    /// until [`release`](Self::release) or [`notify`](Self::notify). The agent refuses while
    /// a command runs.
    ///
    /// On an error that is not a refusal the guest may or may not be quiesced. Ask again
    /// with the same `operation_id`, which quiesces it at most once, or `release` it.
    pub fn quiesce(&mut self, operation_id: u64, timeout: Duration) -> Result<(), ClientError> {
        let asked = Msg::Quiesce {
            operation_id,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        };
        match self.request(&asked)? {
            Msg::Quiesced => Ok(()),
            other => Err(unexpected("Quiesced", &other)),
        }
    }

    /// End the quiesce asked for as `operation_id` on a machine that runs on as itself: a
    /// fork's parent, or a snapshot that was given up. The guest's programs are told nothing.
    /// It does nothing when the guest is not quiesced for `operation_id`, so it is safe to
    /// send without knowing whether the quiesce took, and again.
    pub fn release(&mut self, operation_id: u64) -> Result<(), ClientError> {
        self.notify(LifecycleEvent::Continued, operation_id, 0)
    }

    /// Tell the agent what became of the machine. After a restore that is
    /// [`LifecycleEvent::Resumed`] or [`LifecycleEvent::Cloned`], with the caller's name for
    /// the restore (under the rule [`quiesce`](Self::quiesce) gives) and the host's wall time
    /// in nanoseconds since the Unix epoch: the agent sets the guest's clock and tells its
    /// programs, once per `operation_id`. Ends whatever quiesce the machine was saved in.
    /// A refusal means part of that was not done; the same call again, from this client or
    /// another, does that part, and only an `Ok` says the restore was applied.
    pub fn notify(
        &mut self,
        event: LifecycleEvent,
        operation_id: u64,
        wall_time_unix_ns: u64,
    ) -> Result<(), ClientError> {
        let told = Msg::Lifecycle {
            event,
            operation_id,
            wall_time_unix_ns,
        };
        match self.request(&told)? {
            Msg::LifecycleAck => Ok(()),
            other => Err(unexpected("LifecycleAck", &other)),
        }
    }

    /// Give the stream back.
    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }

    fn request(&mut self, msg: &Msg) -> Result<Msg, ClientError> {
        let id = self.send(msg)?;
        loop {
            match self.recv()? {
                (got, Msg::Error { code, message }) if got == id => {
                    return Err(ClientError::Refused { code, message });
                }
                (got, reply) if got == id => return Ok(reply),
                // Not this request's: the late answer to one this client gave up on, or to
                // one the host asked before the machine was saved, which this client never saw.
                _ => {}
            }
        }
    }
}

fn read_frame<R: Read>(
    reader: &mut R,
    max_payload: usize,
) -> Result<Option<(FrameHeader, Msg)>, ClientError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < FrameHeader::WIRE_LEN {
        match reader.read(&mut hdr_buf[read_so_far..]) {
            Ok(0) if read_so_far == 0 => return Ok(None),
            Ok(0) => {
                return Err(ClientError::Protocol(format!(
                    "truncated frame: expected {} bytes, got {read_so_far}",
                    FrameHeader::WIRE_LEN
                )));
            }
            Ok(n) => read_so_far += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ClientError::Io(e)),
        }
    }

    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|source| ClientError::Protocol(format!("invalid frame header: {source}")))?;

    let Some(payload_len) = usize::try_from(hdr.payload_len)
        .ok()
        .filter(|&n| n <= max_payload)
    else {
        return Err(ClientError::Protocol(format!(
            "frame payload length {} exceeds maximum {max_payload}",
            hdr.payload_len
        )));
    };

    let mut payload = Vec::with_capacity(payload_len.min(READ_CHUNK_SIZE));
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while payload.len() < payload_len {
        let want = (payload_len - payload.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => {
                return Err(ClientError::Protocol(format!(
                    "truncated frame: expected {} bytes, got {}",
                    FrameHeader::WIRE_LEN + payload_len,
                    FrameHeader::WIRE_LEN + payload.len()
                )));
            }
            Ok(n) => payload.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ClientError::Io(e)),
        }
    }

    let msg = Msg::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|source| ClientError::Protocol(format!("invalid frame payload: {source}")))?;
    Ok(Some((hdr, msg)))
}

fn unexpected(wanted: &str, got: &Msg) -> ClientError {
    ClientError::Protocol(format!("expected {wanted}, got {}", name(got)))
}

/// A message's variant, without the payload an exec result or an error may carry.
fn name(msg: &Msg) -> String {
    let debug = format!("{msg:?}");
    let end = debug
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(debug.len());
    debug[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn hello_captures_agent_info_and_handles_quiesce_lifecycle() {
        let mut agent_out = Vec::new();
        agent_out.extend_from_slice(
            &Msg::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
            .encode_frame_with_version(PROTOCOL_VERSION, 1)
            .unwrap(),
        );
        agent_out.extend_from_slice(
            &Msg::AgentInfo {
                agent_version: "v1".to_owned(),
                guest_os: "linux".to_owned(),
                guest_arch: "x86_64".to_owned(),
            }
            .encode_frame_with_version(PROTOCOL_VERSION, 0)
            .unwrap(),
        );
        agent_out.extend_from_slice(
            &Msg::Quiesced
                .encode_frame_with_version(PROTOCOL_VERSION, 2)
                .unwrap(),
        );
        agent_out.extend_from_slice(
            &Msg::LifecycleAck
                .encode_frame_with_version(PROTOCOL_VERSION, 3)
                .unwrap(),
        );

        let mut host_out = Vec::new();
        let mut client = Client::hello(Cursor::new(agent_out), &mut host_out).unwrap();
        assert!(client.agent_info().is_none());

        client.quiesce(99, Duration::from_secs(5)).unwrap();
        assert_eq!(
            client.agent_info(),
            Some(&AgentInfo {
                agent_version: "v1".to_owned(),
                guest_os: "linux".to_owned(),
                guest_arch: "x86_64".to_owned(),
            })
        );
        client.release(99).unwrap();
    }
}
