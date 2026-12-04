use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_svid::{ATTACH_TICKET_HEADER, AttachTicketKind};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::control_stream::{ControlFrame, ControlStreamError, ResumableByteStream};

use super::config::{
    AttachHandshakeMode, DEFAULT_MAX_HANDSHAKE_HEADER_BYTES, EXPECTED_JOB_ID_HEADER,
    EXPECTED_KIND_HEADER, EXPECTED_SESSION_ID_HEADER, RAW_ATTACH_MAGIC, RAW_ATTACH_VERSION,
    RAW_FLAG_JOB_ID, RAW_FLAG_KIND, RAW_FLAG_SESSION_ID, RESP_SERVER_ACK_OFFSET_HEADER,
    RESP_SERVER_SEND_OFFSET_HEADER, RESP_SESSION_ID_HEADER, RESUME_OFFSET_HEADER,
    SEND_OFFSET_HEADER,
};
use super::handshake::find_http_header_end;

/// Handshake acceptance metadata returned by [`DirectAttachClient::connect`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttachHandshakeAck {
    pub session_id: u128,
    pub control_ipv6: Option<Ipv6Addr>,
    pub epoch: Option<PlacementEpoch>,
    pub server_ack_offset: u64,
    pub server_send_offset: u64,
}

/// Errors produced by [`DirectAttachClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectAttachError {
    Rejected { code: u16, message: String },
    Stream(ControlStreamError),
}

impl fmt::Display for DirectAttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { code, message } => {
                write!(f, "direct attach rejected ({code}): {message}")
            }
            Self::Stream(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DirectAttachError {}

impl From<ControlStreamError> for DirectAttachError {
    fn from(e: ControlStreamError) -> Self {
        Self::Stream(e)
    }
}

impl From<io::Error> for DirectAttachError {
    fn from(e: io::Error) -> Self {
        Self::Stream(ControlStreamError::Io(e.to_string()))
    }
}

/// Resumable direct-attach client speaking either HTTP/1.1 Upgrade (`X-Rvisor-Attach-Ticket`)
/// or raw `RVAT` framed direct-attach handshakes against [`super::AttachProxy`].
pub struct DirectAttachClient {
    mode: AttachHandshakeMode,
    ticket: String,
    expected_job_id: Option<JobId>,
    expected_session_id: Option<u128>,
    expected_kind: Option<AttachTicketKind>,
    stream_state: ResumableByteStream,
    conn: Option<TcpStream>,
    pending_read: Vec<u8>,
    last_ack: Option<AttachHandshakeAck>,
}

impl DirectAttachClient {
    /// Creates a new resumable direct-attach client for `session_id` using `ticket`.
    pub fn new(
        mode: AttachHandshakeMode,
        session_id: u128,
        ticket: impl Into<String>,
        max_replay_bytes: usize,
    ) -> Self {
        Self {
            mode,
            ticket: ticket.into(),
            expected_job_id: None,
            expected_session_id: None,
            expected_kind: None,
            stream_state: ResumableByteStream::new(session_id, max_replay_bytes),
            conn: None,
            pending_read: Vec::new(),
            last_ack: None,
        }
    }

    /// Replace the signed attach ticket (for example, with a fresh ticket before reconnecting
    /// after an edge disconnect or live sandbox move).
    pub fn set_ticket(&mut self, ticket: impl Into<String>) {
        self.ticket = ticket.into();
    }

    /// Optionally assert `X-Rvisor-Job-Id` in the handshake.
    pub fn with_expected_job_id(mut self, job_id: JobId) -> Self {
        self.expected_job_id = Some(job_id);
        self
    }

    /// Optionally assert `X-Rvisor-Session-Id` in the handshake.
    pub fn with_expected_session_id(mut self, session_id: u128) -> Self {
        self.expected_session_id = Some(session_id);
        self
    }

    /// Optionally assert `X-Rvisor-Kind` in the handshake.
    pub fn with_expected_kind(mut self, kind: AttachTicketKind) -> Self {
        self.expected_kind = Some(kind);
        self
    }

    /// Connect or reconnect to `proxy_addr`, replaying any unacknowledged client bytes from
    /// `server_ack_offset` with zero loss and zero duplication.
    pub fn connect(
        &mut self,
        proxy_addr: SocketAddr,
    ) -> Result<AttachHandshakeAck, DirectAttachError> {
        let mut sock = TcpStream::connect_timeout(&proxy_addr, Duration::from_secs(5))?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));

        let client_ack_offset = self.stream_state.recv_next_offset();
        let client_send_offset = self.stream_state.send_next_offset();

        let (ack, leftover) = match self.mode {
            AttachHandshakeMode::HttpUpgrade => {
                self.send_http_upgrade(&mut sock, client_ack_offset, client_send_offset)?;
                read_http_upgrade_response(&mut sock)?
            }
            AttachHandshakeMode::RawFramed => {
                self.send_raw_handshake(&mut sock, client_ack_offset, client_send_offset)?;
                let ack = match ControlFrame::read_from(&mut sock)? {
                    ControlFrame::OpenAck {
                        session_id,
                        server_ack_offset,
                        server_send_offset,
                        control_ipv6,
                        epoch,
                    } => AttachHandshakeAck {
                        session_id,
                        control_ipv6: Some(control_ipv6),
                        epoch: Some(epoch),
                        server_ack_offset,
                        server_send_offset,
                    },
                    ControlFrame::Error { code, message } => {
                        return Err(DirectAttachError::Rejected { code, message });
                    }
                    _ => {
                        return Err(DirectAttachError::Stream(
                            ControlStreamError::MalformedFrame,
                        ));
                    }
                };
                (ack, Vec::new())
            }
        };

        self.stream_state.apply_peer_ack(ack.server_ack_offset);
        let to_replay = self.stream_state.replay_from(ack.server_ack_offset)?;
        if !to_replay.is_empty() {
            ControlFrame::Data {
                seq_offset: ack.server_ack_offset,
                payload: to_replay,
            }
            .write_to(&mut sock)?;
        }

        self.conn = Some(sock);
        self.pending_read = leftover;
        self.last_ack = Some(ack);
        Ok(ack)
    }

    fn send_http_upgrade(
        &self,
        sock: &mut TcpStream,
        client_ack_offset: u64,
        client_send_offset: u64,
    ) -> io::Result<()> {
        let mut req = format!(
            "GET /attach HTTP/1.1\r\n\
             Host: attach.rvisor.internal\r\n\
             Connection: Upgrade\r\n\
             Upgrade: rvisor-attach\r\n\
             {ATTACH_TICKET_HEADER}: {}\r\n\
             {RESUME_OFFSET_HEADER}: {client_ack_offset}\r\n\
             {SEND_OFFSET_HEADER}: {client_send_offset}\r\n",
            self.ticket
        );
        if let Some(job_id) = self.expected_job_id {
            req.push_str(&format!("{EXPECTED_JOB_ID_HEADER}: {}\r\n", job_id));
        }
        if let Some(sid) = self.expected_session_id {
            req.push_str(&format!("{EXPECTED_SESSION_ID_HEADER}: {sid}\r\n"));
        }
        if let Some(kind) = self.expected_kind {
            let k = match kind {
                AttachTicketKind::Pty => "pty",
                AttachTicketKind::Exec => "exec",
            };
            req.push_str(&format!("{EXPECTED_KIND_HEADER}: {k}\r\n"));
        }
        req.push_str("\r\n");
        sock.write_all(req.as_bytes())?;
        sock.flush()
    }

    fn send_raw_handshake(
        &self,
        sock: &mut TcpStream,
        client_ack_offset: u64,
        client_send_offset: u64,
    ) -> io::Result<()> {
        let mut flags = 0u8;
        if self.expected_job_id.is_some() {
            flags |= RAW_FLAG_JOB_ID;
        }
        if self.expected_session_id.is_some() {
            flags |= RAW_FLAG_SESSION_ID;
        }
        if self.expected_kind.is_some() {
            flags |= RAW_FLAG_KIND;
        }
        let ticket_bytes = self.ticket.as_bytes();
        let ticket_len = u16::try_from(ticket_bytes.len()).unwrap_or(u16::MAX);

        let mut buf = Vec::with_capacity(24 + ticket_bytes.len() + 27);
        buf.extend_from_slice(&RAW_ATTACH_MAGIC);
        buf.push(RAW_ATTACH_VERSION);
        buf.push(flags);
        buf.extend_from_slice(&client_ack_offset.to_le_bytes());
        buf.extend_from_slice(&client_send_offset.to_le_bytes());
        buf.extend_from_slice(&ticket_len.to_le_bytes());
        buf.extend_from_slice(&ticket_bytes[..ticket_len as usize]);
        if let Some(job_id) = self.expected_job_id {
            buf.extend_from_slice(&job_id.to_le_bytes());
        }
        if let Some(sid) = self.expected_session_id {
            buf.extend_from_slice(&sid.to_le_bytes());
        }
        if let Some(kind) = self.expected_kind {
            buf.push(kind as u8);
        }
        sock.write_all(&buf)?;
        sock.flush()
    }

    /// Simulate an abrupt disconnect (client drop, edge restart, or live move cutover).
    pub fn disconnect(&mut self) {
        self.pending_read.clear();
        if let Some(s) = self.conn.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Enqueue outbound bytes into the resumable stream and send immediately if connected.
    pub fn send_bytes(&mut self, data: &[u8]) -> Result<u64, DirectAttachError> {
        let offset = self.stream_state.enqueue_outbound(data);
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Data {
                seq_offset: offset,
                payload: data.to_vec(),
            }
            .write_to(sock)?;
        }
        Ok(offset)
    }

    /// Send a PTY resize event over the active connection.
    pub fn resize_pty(&mut self, cols: u16, rows: u16) -> Result<(), DirectAttachError> {
        let sock = self.conn.as_mut().ok_or_else(|| {
            DirectAttachError::Stream(ControlStreamError::Io("not connected".into()))
        })?;
        ControlFrame::ResizePty { cols, rows }.write_to(sock)?;
        Ok(())
    }

    /// Send a clean session close frame.
    pub fn close(&mut self, exit_code: i32) -> Result<(), DirectAttachError> {
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Close { exit_code }.write_to(sock)?;
        }
        Ok(())
    }

    /// Read frames until `target_bytes` of fresh, deduplicated server bytes are collected.
    pub fn recv_exact_output(&mut self, target_bytes: usize) -> Result<Vec<u8>, DirectAttachError> {
        let mut collected = Vec::with_capacity(target_bytes);
        while collected.len() < target_bytes {
            let frame = self.read_next_frame()?;
            match frame {
                ControlFrame::Data {
                    seq_offset,
                    payload,
                } => {
                    let fresh = self.stream_state.receive_inbound(seq_offset, &payload)?;
                    collected.extend_from_slice(&fresh);
                    let ack_off = self.stream_state.recv_next_offset();
                    if let Some(ref mut sock) = self.conn {
                        ControlFrame::Ack {
                            ack_offset: ack_off,
                        }
                        .write_to(sock)?;
                    }
                }
                ControlFrame::Ack { ack_offset } => {
                    self.stream_state.apply_peer_ack(ack_offset);
                }
                ControlFrame::Error { code, message } => {
                    return Err(DirectAttachError::Rejected { code, message });
                }
                ControlFrame::Close { .. } => break,
                _ => {}
            }
        }
        Ok(collected)
    }

    fn read_next_frame(&mut self) -> Result<ControlFrame, DirectAttachError> {
        let sock = self.conn.as_mut().ok_or_else(|| {
            DirectAttachError::Stream(ControlStreamError::Io("not connected".into()))
        })?;
        if self.pending_read.is_empty() {
            return Ok(ControlFrame::read_from(sock)?);
        }
        let mut reader = PrefixedReader {
            prefix: &mut self.pending_read,
            inner: sock,
        };
        Ok(ControlFrame::read_from(&mut reader)?)
    }

    pub const fn recv_offset(&self) -> u64 {
        self.stream_state.recv_next_offset()
    }

    pub const fn send_offset(&self) -> u64 {
        self.stream_state.send_next_offset()
    }

    pub const fn last_ack(&self) -> Option<AttachHandshakeAck> {
        self.last_ack
    }
}

struct PrefixedReader<'a, R> {
    prefix: &'a mut Vec<u8>,
    inner: &'a mut R,
}

impl<R: Read> Read for PrefixedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.prefix.is_empty() {
            let n = buf.len().min(self.prefix.len());
            buf[..n].copy_from_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

pub(super) fn read_http_upgrade_response(
    sock: &mut impl Read,
) -> Result<(AttachHandshakeAck, Vec<u8>), DirectAttachError> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = sock.read(&mut tmp)?;
        if n == 0 {
            return Err(DirectAttachError::Stream(ControlStreamError::Io(
                "EOF reading HTTP upgrade response".into(),
            )));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_http_header_end(&buf) {
            break pos;
        }
        if buf.len() > DEFAULT_MAX_HANDSHAKE_HEADER_BYTES {
            return Err(DirectAttachError::Stream(
                ControlStreamError::MalformedFrame,
            ));
        }
    };

    let head = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| DirectAttachError::Stream(ControlStreamError::MalformedFrame))?;
    let leftover = buf[header_end..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(DirectAttachError::Stream(
        ControlStreamError::MalformedFrame,
    ))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?;

    if status_code != 101 {
        let body_msg = String::from_utf8_lossy(&leftover).trim().to_owned();
        let message = if body_msg.is_empty() {
            status_line.to_owned()
        } else {
            body_msg
        };
        return Err(DirectAttachError::Rejected {
            code: status_code,
            message,
        });
    }

    let mut session_id: Option<u128> = None;
    let mut server_ack_offset: u64 = 0;
    let mut server_send_offset: u64 = 0;

    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case(RESP_SESSION_ID_HEADER) {
            session_id = val.parse::<u128>().ok();
        } else if name.eq_ignore_ascii_case(RESP_SERVER_ACK_OFFSET_HEADER) {
            server_ack_offset = val.parse::<u64>().unwrap_or(0);
        } else if name.eq_ignore_ascii_case(RESP_SERVER_SEND_OFFSET_HEADER) {
            server_send_offset = val.parse::<u64>().unwrap_or(0);
        }
    }

    let ack = AttachHandshakeAck {
        session_id: session_id.ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?,
        control_ipv6: None,
        epoch: None,
        server_ack_offset,
        server_send_offset,
    };

    Ok((ack, leftover))
}
