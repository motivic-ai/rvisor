use std::io::{self, ErrorKind, Read, Write};

use crate::error::{DataError, StatusCode};

use super::{
    BinWriter, DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, FLAG_RESPONSE, FLAG_STREAM_END,
    FRAME_HEADER_LEN, KNOWN_FLAGS_MASK, MAX_DATA_FRAME_LEN, Opcode, encode_error_payload,
    is_supported_data_version,
};

/// Raw unvalidated 24-byte `RVDT` header parsed off the wire.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RawFrameHeader {
    pub magic: [u8; 4],
    pub version: u16,
    pub flags: u16,
    pub opcode: u16,
    pub status: u16,
    pub stream_id: u64,
    pub payload_len: u32,
}

impl RawFrameHeader {
    #[inline]
    pub fn decode(bytes: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            magic: [bytes[0], bytes[1], bytes[2], bytes[3]],
            version: u16::from_le_bytes([bytes[4], bytes[5]]),
            flags: u16::from_le_bytes([bytes[6], bytes[7]]),
            opcode: u16::from_le_bytes([bytes[8], bytes[9]]),
            status: u16::from_le_bytes([bytes[10], bytes[11]]),
            stream_id: u64::from_le_bytes([
                bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18],
                bytes[19],
            ]),
            payload_len: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        }
    }

    #[inline]
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&self.magic);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..10].copy_from_slice(&self.opcode.to_le_bytes());
        out[10..12].copy_from_slice(&self.status.to_le_bytes());
        out[12..20].copy_from_slice(&self.stream_id.to_le_bytes());
        out[20..24].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    /// Check stream framing invariants (`magic` and `payload_len`) BEFORE allocating any payload.
    pub fn check_framing(&self) -> Result<(), DataError> {
        if self.magic != DATA_FRAME_MAGIC {
            return Err(DataError::InvalidFrame(format!(
                "invalid magic bytes: {:?}",
                self.magic
            )));
        }
        if self.payload_len > MAX_DATA_FRAME_LEN {
            return Err(DataError::InvalidFrame(format!(
                "payload length {} exceeds max {MAX_DATA_FRAME_LEN}",
                self.payload_len
            )));
        }
        Ok(())
    }

    /// Validate semantic header fields (`version`, `flags`, `opcode`, `status`).
    pub fn validate(&self, expect_response: bool) -> Result<FrameHeader, DataError> {
        self.check_framing()?;
        if !is_supported_data_version(self.version) {
            return Err(DataError::InvalidFrame(format!(
                "unsupported protocol version {}",
                self.version
            )));
        }
        if (self.flags & !KNOWN_FLAGS_MASK) != 0 {
            return Err(DataError::InvalidFrame(format!(
                "unknown frame flags 0x{:04x}",
                self.flags & !KNOWN_FLAGS_MASK
            )));
        }
        let is_resp = (self.flags & FLAG_RESPONSE) != 0;
        if is_resp != expect_response {
            return Err(DataError::InvalidFrame(if expect_response {
                "expected response frame (FLAG_RESPONSE missing)".into()
            } else {
                "unexpected FLAG_RESPONSE on client request".into()
            }));
        }
        let status = StatusCode::from_u16(self.status).ok_or_else(|| {
            DataError::InvalidFrame(format!("unknown status code {}", self.status))
        })?;
        if !expect_response && status != StatusCode::Ok {
            return Err(DataError::InvalidFrame(format!(
                "non-zero status {} on request frame",
                self.status
            )));
        }
        let opcode = Opcode::from_u16(self.opcode).ok_or_else(|| {
            DataError::InvalidFrame(format!("unknown opcode 0x{:04x}", self.opcode))
        })?;
        if !expect_response
            && matches!(opcode, Opcode::GrantPresent | Opcode::GrantPresentForwarded)
            && self.flags & FLAG_GRANT != 0
        {
            return Err(DataError::InvalidFrame(format!(
                "{opcode:?} cannot carry FLAG_GRANT"
            )));
        }
        Ok(FrameHeader {
            version: self.version,
            flags: self.flags,
            opcode,
            status,
            stream_id: self.stream_id,
            payload_len: self.payload_len,
        })
    }
}

/// Validated 24-byte `RVDT` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub flags: u16,
    pub opcode: Opcode,
    pub status: StatusCode,
    pub stream_id: u64,
    pub payload_len: u32,
}

impl FrameHeader {
    #[inline]
    pub fn request(opcode: Opcode, flags: u16, stream_id: u64, payload_len: u32) -> Self {
        Self {
            version: DATA_PROTO_VERSION,
            flags: flags & !FLAG_RESPONSE,
            opcode,
            status: StatusCode::Ok,
            stream_id,
            payload_len,
        }
    }

    #[inline]
    pub fn response(opcode: Opcode, status: StatusCode, stream_id: u64, payload_len: u32) -> Self {
        Self {
            version: DATA_PROTO_VERSION,
            flags: FLAG_RESPONSE | FLAG_STREAM_END,
            opcode,
            status,
            stream_id,
            payload_len,
        }
    }

    #[inline]
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        RawFrameHeader {
            magic: DATA_FRAME_MAGIC,
            version: self.version,
            flags: self.flags,
            opcode: self.opcode as u16,
            status: self.status as u16,
            stream_id: self.stream_id,
            payload_len: self.payload_len,
        }
        .encode()
    }
}

/// Write a complete `RVDT` frame (header + payload) into `w`.
#[inline]
pub fn write_frame<W: Write>(
    w: &mut W,
    header: &FrameHeader,
    payload: &[u8],
) -> Result<(), DataError> {
    if payload.len() > MAX_DATA_FRAME_LEN as usize {
        return Err(DataError::InvalidFrame(format!(
            "outgoing payload {} exceeds max {MAX_DATA_FRAME_LEN}",
            payload.len()
        )));
    }
    let mut hdr = *header;
    hdr.payload_len = payload.len() as u32;
    w.write_all(&hdr.encode())?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    Ok(())
}

/// Write a raw error response frame (even if incoming opcode was unknown).
#[inline]
pub fn write_raw_error_frame<W: Write>(
    w: &mut W,
    raw_opcode: u16,
    stream_id: u64,
    err: &DataError,
    scratch: &mut BinWriter,
) -> Result<(), DataError> {
    scratch.clear();
    encode_error_payload(err, scratch);
    let payload = scratch.as_slice();
    let raw = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: FLAG_RESPONSE | FLAG_STREAM_END,
        opcode: raw_opcode,
        status: err.status_code() as u16,
        stream_id,
        payload_len: payload.len() as u32,
    };
    w.write_all(&raw.encode())?;
    w.write_all(payload)?;
    Ok(())
}

/// Read one raw `RVDT` frame into `payload_buf`, returning `Ok(None)` on clean EOF at frame boundary.
///
/// Enforces `magic` and `payload_len <= MAX_DATA_FRAME_LEN` BEFORE resizing `payload_buf`.
pub fn read_raw_frame<R: Read>(
    r: &mut R,
    payload_buf: &mut Vec<u8>,
) -> Result<Option<RawFrameHeader>, DataError> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < FRAME_HEADER_LEN {
        match r.read(&mut hdr_bytes[read_so_far..]) {
            Ok(0) => {
                if read_so_far == 0 {
                    return Ok(None);
                }
                return Err(DataError::InvalidFrame(format!(
                    "unexpected EOF after {read_so_far} header bytes"
                )));
            }
            Ok(n) => read_so_far += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    let raw = RawFrameHeader::decode(&hdr_bytes);
    raw.check_framing()?;
    let len = raw.payload_len as usize;
    payload_buf.clear();
    payload_buf.resize(len, 0);
    if len > 0 {
        read_exact_retry(r, payload_buf)?;
    }
    Ok(Some(raw))
}

fn read_exact_retry<R: Read>(r: &mut R, mut buf: &mut [u8]) -> Result<(), DataError> {
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => {
                return Err(DataError::InvalidFrame(
                    "unexpected EOF reading frame payload".into(),
                ));
            }
            Ok(n) => {
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(())
}

/// Helper to read a frame while ignoring spurious `WouldBlock`/`TimedOut` on idle sockets only
/// when `allow_idle_timeout` is handled by caller. Exposed here for reuse in client/server.
pub fn write_all_retry<W: Write>(w: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole frame",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
