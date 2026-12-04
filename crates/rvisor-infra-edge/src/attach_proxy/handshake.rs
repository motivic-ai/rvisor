use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_svid::{ATTACH_TICKET_HEADER, AttachTicketKind, MAX_ATTACH_TICKET_LEN};
use rvisor_protocol::JobId;

use crate::control_stream::{ControlFrame, ControlStreamKind};

use super::config::{
    AttachHandshakeMode, EXPECTED_JOB_ID_HEADER, EXPECTED_KIND_HEADER, EXPECTED_SESSION_ID_HEADER,
    RAW_ATTACH_MAGIC, RAW_ATTACH_VERSION, RAW_FLAG_JOB_ID, RAW_FLAG_KIND, RAW_FLAG_SESSION_ID,
    RELAY_POLL_SLICE, RESUME_OFFSET_HEADER, SEND_OFFSET_HEADER,
};

#[derive(Debug)]
pub(super) struct ParsedHandshake {
    pub(super) mode: AttachHandshakeMode,
    pub(super) ticket: String,
    pub(super) client_ack_offset: u64,
    pub(super) client_send_offset: u64,
    pub(super) expected_job_id: Option<JobId>,
    pub(super) expected_session_id: Option<u128>,
    pub(super) expected_kind: Option<AttachTicketKind>,
    pub(super) leftover: Vec<u8>,
}

pub(super) enum HandshakeReadError {
    TooLarge(AttachHandshakeMode, &'static str),
    Malformed(AttachHandshakeMode, String),
    Io,
}

fn read_chunk_with_deadline(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<usize, HandshakeReadError> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(HandshakeReadError::Io);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HandshakeReadError::Io);
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(RELAY_POLL_SLICE);
        if slice.is_zero() {
            return Err(HandshakeReadError::Io);
        }
        let _ = stream.set_read_timeout(Some(slice));
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => return Err(HandshakeReadError::Io),
        }
    }
}

fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), HandshakeReadError> {
    while !buf.is_empty() {
        let n = read_chunk_with_deadline(stream, buf, deadline, stop)?;
        if n == 0 {
            return Err(HandshakeReadError::Io);
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

pub(super) fn read_handshake(
    stream: &mut TcpStream,
    max_header_bytes: usize,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let mut prefix = [0u8; 4];
    read_exact_with_deadline(stream, &mut prefix, deadline, stop)?;

    if prefix == RAW_ATTACH_MAGIC {
        read_raw_handshake(stream, deadline, stop)
    } else if &prefix == b"GET " || &prefix == b"POST" {
        read_http_handshake(stream, &prefix, max_header_bytes, deadline, stop)
    } else {
        Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "unrecognized attach handshake prefix".into(),
        ))
    }
}

fn read_raw_handshake(
    stream: &mut TcpStream,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let mut fixed = [0u8; 1 + 1 + 8 + 8 + 2];
    read_exact_with_deadline(stream, &mut fixed, deadline, stop)?;
    let version = fixed[0];
    if version != RAW_ATTACH_VERSION {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            format!("unsupported raw attach version {version}"),
        ));
    }
    let flags = fixed[1];
    let client_ack_offset = u64::from_le_bytes(fixed[2..10].try_into().unwrap());
    let client_send_offset = u64::from_le_bytes(fixed[10..18].try_into().unwrap());
    let ticket_len = u16::from_le_bytes(fixed[18..20].try_into().unwrap()) as usize;

    if ticket_len == 0 {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "missing attach ticket".into(),
        ));
    }
    if ticket_len > MAX_ATTACH_TICKET_LEN {
        return Err(HandshakeReadError::TooLarge(
            AttachHandshakeMode::RawFramed,
            "attach ticket exceeds maximum length",
        ));
    }

    let mut ticket_buf = vec![0u8; ticket_len];
    read_exact_with_deadline(stream, &mut ticket_buf, deadline, stop)?;
    let ticket = String::from_utf8(ticket_buf).map_err(|_| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "attach ticket is not valid UTF-8".into(),
        )
    })?;

    let expected_job_id = if flags & RAW_FLAG_JOB_ID != 0 {
        let mut jb = [0u8; JobId::WIRE_LEN];
        read_exact_with_deadline(stream, &mut jb, deadline, stop)?;
        Some(JobId::from_le_bytes(jb))
    } else {
        None
    };

    let expected_session_id = if flags & RAW_FLAG_SESSION_ID != 0 {
        let mut sb = [0u8; 16];
        read_exact_with_deadline(stream, &mut sb, deadline, stop)?;
        Some(u128::from_le_bytes(sb))
    } else {
        None
    };

    let expected_kind = if flags & RAW_FLAG_KIND != 0 {
        let mut kb = [0u8; 1];
        read_exact_with_deadline(stream, &mut kb, deadline, stop)?;
        match kb[0] {
            1 => Some(AttachTicketKind::Pty),
            2 => Some(AttachTicketKind::Exec),
            other => {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::RawFramed,
                    format!("unknown attach kind {other}"),
                ));
            }
        }
    } else {
        None
    };

    Ok(ParsedHandshake {
        mode: AttachHandshakeMode::RawFramed,
        ticket,
        client_ack_offset,
        client_send_offset,
        expected_job_id,
        expected_session_id,
        expected_kind,
        leftover: Vec::new(),
    })
}

fn read_http_handshake(
    stream: &mut TcpStream,
    prefix: &[u8; 4],
    max_header_bytes: usize,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let limit = max_header_bytes.max(1024);
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(prefix);

    let mut header_end = None;
    let mut tmp = [0u8; 1024];
    while header_end.is_none() {
        let n = read_chunk_with_deadline(stream, &mut tmp, deadline, stop)?;
        if n == 0 {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "unexpected EOF before end of HTTP headers".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_http_header_end(&buf) {
            if pos > limit {
                return Err(HandshakeReadError::TooLarge(
                    AttachHandshakeMode::HttpUpgrade,
                    "HTTP attach headers exceed maximum length",
                ));
            }
            header_end = Some(pos);
        } else if buf.len() > limit {
            return Err(HandshakeReadError::TooLarge(
                AttachHandshakeMode::HttpUpgrade,
                "HTTP attach headers exceed maximum length",
            ));
        }
    }

    let end = header_end.expect("loop terminated with Some");
    let head_bytes = &buf[..end - 4];
    let leftover = buf[end..].to_vec();

    let head = std::str::from_utf8(head_bytes).map_err(|_| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "HTTP headers are not valid UTF-8".into(),
        )
    })?;

    let mut lines = head.split("\r\n");
    let req_line = lines.next().ok_or_else(|| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "missing HTTP request line".into(),
        )
    })?;
    if req_line.contains('\r') || req_line.contains('\n') {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "bare CR or LF in HTTP request line".into(),
        ));
    }

    let mut ticket: Option<String> = None;
    let mut client_ack_offset: Option<u64> = None;
    let mut client_send_offset: Option<u64> = None;
    let mut expected_job_id: Option<JobId> = None;
    let mut expected_session_id: Option<u128> = None;
    let mut expected_kind: Option<AttachTicketKind> = None;

    for line in lines {
        if line.contains('\r') || line.contains('\n') {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "bare CR or LF in HTTP header line".into(),
            ));
        }
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "malformed HTTP header line".into(),
            ));
        };
        let name = name.trim();
        let val = val.trim();

        if name.eq_ignore_ascii_case(ATTACH_TICKET_HEADER) {
            if ticket.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {ATTACH_TICKET_HEADER} header"),
                ));
            }
            if val.len() > MAX_ATTACH_TICKET_LEN {
                return Err(HandshakeReadError::TooLarge(
                    AttachHandshakeMode::HttpUpgrade,
                    "attach ticket exceeds maximum length",
                ));
            }
            ticket = Some(val.to_owned());
        } else if name.eq_ignore_ascii_case(RESUME_OFFSET_HEADER) {
            if client_ack_offset.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {RESUME_OFFSET_HEADER} header"),
                ));
            }
            client_ack_offset = Some(val.parse::<u64>().map_err(|_| {
                HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("invalid {RESUME_OFFSET_HEADER}"),
                )
            })?);
        } else if name.eq_ignore_ascii_case(SEND_OFFSET_HEADER) {
            if client_send_offset.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {SEND_OFFSET_HEADER} header"),
                ));
            }
            client_send_offset = Some(val.parse::<u64>().map_err(|_| {
                HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("invalid {SEND_OFFSET_HEADER}"),
                )
            })?);
        } else if name.eq_ignore_ascii_case(EXPECTED_JOB_ID_HEADER) {
            if expected_job_id.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_JOB_ID_HEADER} header"),
                ));
            }
            expected_job_id = Some(parse_job_id_str(val).map_err(|msg| {
                HandshakeReadError::Malformed(AttachHandshakeMode::HttpUpgrade, msg)
            })?);
        } else if name.eq_ignore_ascii_case(EXPECTED_SESSION_ID_HEADER) {
            if expected_session_id.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_SESSION_ID_HEADER} header"),
                ));
            }
            let sid = parse_u128_str(val).map_err(|msg| {
                HandshakeReadError::Malformed(AttachHandshakeMode::HttpUpgrade, msg)
            })?;
            expected_session_id = Some(sid);
        } else if name.eq_ignore_ascii_case(EXPECTED_KIND_HEADER) {
            if expected_kind.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_KIND_HEADER} header"),
                ));
            }
            let kind = match val.to_ascii_lowercase().as_str() {
                "pty" => AttachTicketKind::Pty,
                "exec" => AttachTicketKind::Exec,
                _ => {
                    return Err(HandshakeReadError::Malformed(
                        AttachHandshakeMode::HttpUpgrade,
                        format!("invalid {EXPECTED_KIND_HEADER}"),
                    ));
                }
            };
            expected_kind = Some(kind);
        }
    }

    let ticket = ticket.ok_or_else(|| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            format!("missing {ATTACH_TICKET_HEADER} header"),
        )
    })?;

    Ok(ParsedHandshake {
        mode: AttachHandshakeMode::HttpUpgrade,
        ticket,
        client_ack_offset: client_ack_offset.unwrap_or(0),
        client_send_offset: client_send_offset.unwrap_or(0),
        expected_job_id,
        expected_session_id,
        expected_kind,
        leftover,
    })
}

pub(super) fn find_http_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

/// Parse the text form of a [`JobId`], with the codec's refusal as a message.
pub fn parse_job_id_str(s: &str) -> Result<JobId, String> {
    s.parse::<JobId>()
        .map_err(|err| format!("invalid job_id: {err}"))
}

fn parse_u128_str(s: &str) -> Result<u128, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u128::from_str_radix(hex, 16).map_err(|e| format!("invalid hex session_id `{s}`: {e}"))
    } else {
        s.parse::<u128>()
            .map_err(|e| format!("invalid session_id `{s}`: {e}"))
    }
}

pub(super) fn write_error_response(
    stream: &mut TcpStream,
    mode: AttachHandshakeMode,
    code: u16,
    message: &str,
) {
    match mode {
        AttachHandshakeMode::HttpUpgrade => {
            let reason = http_reason_phrase(code);
            let resp = format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
                message.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
        AttachHandshakeMode::RawFramed => {
            let _ = ControlFrame::Error {
                code,
                message: message.to_owned(),
            }
            .write_to(stream);
        }
    }
}

fn http_reason_phrase(code: u16) -> &'static str {
    match code {
        101 => "Switching Protocols",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

pub(super) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(super) fn map_ticket_kind(kind: AttachTicketKind) -> ControlStreamKind {
    match kind {
        AttachTicketKind::Pty => ControlStreamKind::Pty,
        AttachTicketKind::Exec => ControlStreamKind::Exec,
    }
}
