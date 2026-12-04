//! `RVDT` wire helpers, canonical key formatting, and bounds-checked payload reader backed by
//! [`rvisor_common::bin::BinReader`].

use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_common::bin::{BinError, BinReader};
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, FLAG_RESPONSE, FLAG_STREAM_END,
    KNOWN_FLAGS_MASK, STATUS_INVALID_FRAME, STATUS_OK,
};

pub(super) type WireResult<T> = Result<T, (u16, String)>;

/// Length-prefixed canonical key so `("a:b", "c")` (`"3:a:b:c"`) and `("a", "b:c")` (`"1:a:b:c"`)
/// can never collide.
pub(super) fn canonical_object_key(namespace: &str, name: &str) -> String {
    format!("{}:{namespace}:{name}", namespace.len())
}

#[inline]
pub(super) fn append_rvdt_header(
    out: &mut Vec<u8>,
    opcode: u16,
    status: u16,
    stream_id: u64,
    payload_len: u32,
) {
    out.extend_from_slice(&DATA_FRAME_MAGIC);
    out.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    out.extend_from_slice(&(FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&payload_len.to_le_bytes());
}

pub(super) fn append_error_frame(
    out: &mut Vec<u8>,
    opcode: u16,
    stream_id: u64,
    status: u16,
    msg: &str,
) {
    let msg_bytes = msg.as_bytes();
    let payload_len = (4 + msg_bytes.len()) as u32;
    append_rvdt_header(out, opcode, status, stream_id, payload_len);
    out.extend_from_slice(&(msg_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(msg_bytes);
}

pub(super) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn map_bin_err(err: BinError) -> (u16, String) {
    match err {
        BinError::UnexpectedEof { needed, remaining } => (
            STATUS_INVALID_FRAME,
            format!("truncated RVDT payload: needed {needed} bytes, {remaining} remaining"),
        ),
        BinError::InvalidUtf8 => (
            STATUS_INVALID_FRAME,
            "invalid UTF-8 string in RVDT frame".into(),
        ),
        BinError::TrailingBytes(n) => (
            STATUS_INVALID_FRAME,
            format!("{n} trailing bytes in RVDT payload"),
        ),
        BinError::LengthExceeded { len, max } => (
            STATUS_INVALID_FRAME,
            format!("RVDT field length {len} exceeds maximum {max}"),
        ),
        BinError::InvalidBool(other) => (
            STATUS_INVALID_FRAME,
            format!("invalid boolean byte {other}"),
        ),
    }
}

pub(super) struct RvdtReader<'a> {
    inner: BinReader<'a>,
}

impl<'a> RvdtReader<'a> {
    #[inline]
    pub(super) const fn new(buf: &'a [u8]) -> Self {
        Self {
            inner: BinReader::new(buf),
        }
    }

    #[inline]
    pub(super) const fn remaining(&self) -> usize {
        self.inner.remaining()
    }

    #[inline]
    pub(super) fn get_u8(&mut self) -> WireResult<u8> {
        self.inner.get_u8().map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_bool_u8(&mut self, field: &str) -> WireResult<bool> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err((
                STATUS_INVALID_FRAME,
                format!("invalid boolean byte {other} for {field}"),
            )),
        }
    }

    #[inline]
    pub(super) fn get_u16(&mut self) -> WireResult<u16> {
        self.inner.get_u16().map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_u32(&mut self) -> WireResult<u32> {
        self.inner.get_u32().map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_u64(&mut self) -> WireResult<u64> {
        self.inner.get_u64().map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_i64(&mut self) -> WireResult<i64> {
        self.inner.get_i64().map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_opt_i64(&mut self) -> WireResult<Option<i64>> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_i64()?)),
            other => Err((STATUS_INVALID_FRAME, format!("invalid opt_i64 tag {other}"))),
        }
    }

    #[inline]
    pub(super) fn get_bytes(&mut self) -> WireResult<&'a [u8]> {
        self.inner
            .get_len_prefixed_u32(usize::MAX)
            .map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_str(&mut self) -> WireResult<&'a str> {
        self.inner.get_str_u32(usize::MAX).map_err(map_bin_err)
    }

    #[inline]
    pub(super) fn get_checked_count(&mut self, min_item_bytes: usize) -> WireResult<usize> {
        let count = self.get_u32()? as usize;
        let min_total = count.checked_mul(min_item_bytes).ok_or_else(|| {
            (
                STATUS_INVALID_FRAME,
                format!("collection count {count} overflows frame bounds"),
            )
        })?;
        if min_total > self.remaining() {
            return Err((
                STATUS_INVALID_FRAME,
                format!(
                    "collection count {count} requires at least {min_total} bytes, {} remaining",
                    self.remaining()
                ),
            ));
        }
        Ok(count)
    }

    #[inline]
    pub(super) fn expect_eof(&self) -> WireResult<()> {
        self.inner.clone().finish_exact().map_err(map_bin_err)
    }
}

pub(super) fn validate_guest_request_header(
    version: u16,
    flags: u16,
    status: u16,
) -> Option<String> {
    if version != DATA_PROTO_VERSION {
        Some(format!("unsupported RVDT protocol version {version}"))
    } else if (flags & !KNOWN_FLAGS_MASK) != 0 {
        Some(format!(
            "unknown RVDT frame flags 0x{:04x}",
            flags & !KNOWN_FLAGS_MASK
        ))
    } else if (flags & FLAG_RESPONSE) != 0 {
        Some("unexpected FLAG_RESPONSE on guest request".to_owned())
    } else if (flags & FLAG_GRANT) != 0 {
        Some("unexpected FLAG_GRANT on guest request".to_owned())
    } else if status != STATUS_OK {
        Some(format!("non-zero status {status} on guest request"))
    } else {
        None
    }
}
