use rvisor_blob::BlobId;
use rvisor_common::bin::{BinError, BinReader as CommonBinReader};

use crate::error::{DataError, StatusCode};

/// Reusable little-endian binary writer backed by a single `Vec<u8>`.
///
/// Retains direct ownership of its `Vec<u8>` buffer (rather than wrapping
/// `rvisor_common::bin::BinWriter`, whose internal buffer is private) so hot-path
/// encoders can reuse allocations via [`Self::clear`], [`Self::reserve`], and
/// in-place length/count backpatching via [`Self::patch_u32`].
#[derive(Clone, Debug, Default)]
pub struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_u128(&mut self, v: u128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_raw(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) {
        let len = u32::try_from(data.len()).expect("wire byte slice exceeds u32::MAX");
        self.write_u32(len);
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    pub fn write_opt_bytes(&mut self, data: Option<&[u8]>) {
        match data {
            None => self.write_u8(0),
            Some(b) => {
                self.write_u8(1);
                self.write_bytes(b);
            }
        }
    }

    #[inline]
    pub fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            None => self.write_u8(0),
            Some(v) => {
                self.write_u8(1);
                self.write_str(v);
            }
        }
    }

    #[inline]
    pub fn write_opt_i64(&mut self, v: Option<i64>) {
        match v {
            None => self.write_u8(0),
            Some(x) => {
                self.write_u8(1);
                self.write_i64(x);
            }
        }
    }

    #[inline]
    pub fn write_opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.write_u8(0),
            Some(x) => {
                self.write_u8(1);
                self.write_u64(x);
            }
        }
    }

    /// Patch a previously written `u32` at byte offset `pos`.
    #[inline]
    pub fn patch_u32(&mut self, pos: usize, v: u32) {
        self.buf[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
}

#[inline]
fn map_bin_err(err: BinError) -> DataError {
    match err {
        BinError::UnexpectedEof { needed, remaining } => DataError::InvalidFrame(format!(
            "truncated payload: needed {needed} bytes, {remaining} remaining"
        )),
        BinError::TrailingBytes(n) => {
            DataError::InvalidFrame(format!("{n} trailing bytes in frame payload"))
        }
        other => DataError::InvalidFrame(other.to_string()),
    }
}

/// Zero-copy little-endian binary reader backed by [`rvisor_common::bin::BinReader`] with
/// strict bounds and trailing-byte validation mapped to [`DataError::InvalidFrame`].
#[derive(Clone, Debug)]
pub struct BinReader<'a> {
    inner: CommonBinReader<'a>,
}

impl<'a> BinReader<'a> {
    #[inline]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self {
            inner: CommonBinReader::new(buf),
        }
    }

    #[inline]
    pub const fn pos(&self) -> usize {
        self.inner.position()
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.inner.remaining()
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8], DataError> {
        self.inner.get_slice(n).map_err(map_bin_err)
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, DataError> {
        self.inner.get_u8().map_err(map_bin_err)
    }

    #[inline]
    pub fn read_bool_u8(&mut self, field: &str) -> Result<bool, DataError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DataError::InvalidFrame(format!(
                "invalid boolean byte {other} for {field}"
            ))),
        }
    }

    #[inline]
    pub fn read_u16(&mut self) -> Result<u16, DataError> {
        self.inner.get_u16().map_err(map_bin_err)
    }

    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, DataError> {
        self.inner.get_u32().map_err(map_bin_err)
    }

    #[inline]
    pub fn read_u64(&mut self) -> Result<u64, DataError> {
        self.inner.get_u64().map_err(map_bin_err)
    }

    #[inline]
    pub fn read_i64(&mut self) -> Result<i64, DataError> {
        self.inner.get_i64().map_err(map_bin_err)
    }

    #[inline]
    pub fn read_u128(&mut self) -> Result<u128, DataError> {
        let bytes = self.inner.get_exact::<16>().map_err(map_bin_err)?;
        Ok(u128::from_le_bytes(bytes))
    }

    #[inline]
    pub fn read_bytes_slice(&mut self) -> Result<&'a [u8], DataError> {
        let len = self.read_u32()? as usize;
        self.take(len)
    }

    /// Read a length-prefixed byte slice and return its `(start_offset, len)` inside the backing buffer.
    #[inline]
    pub fn read_bytes_span(&mut self) -> Result<(u32, u32), DataError> {
        let len = self.read_u32()?;
        let len_usize = len as usize;
        if self.remaining() < len_usize {
            return Err(DataError::InvalidFrame(format!(
                "truncated bytes span: needed {len} bytes, {} remaining",
                self.remaining()
            )));
        }
        let start = self.pos() as u32;
        let _ = self.take(len_usize)?;
        Ok((start, len))
    }

    #[inline]
    pub fn read_bytes_vec(&mut self) -> Result<Vec<u8>, DataError> {
        Ok(self.read_bytes_slice()?.to_vec())
    }

    #[inline]
    pub fn read_str_slice(&mut self) -> Result<&'a str, DataError> {
        let bytes = self.read_bytes_slice()?;
        std::str::from_utf8(bytes)
            .map_err(|_| DataError::InvalidFrame("invalid UTF-8 string in wire frame".into()))
    }

    #[inline]
    pub fn read_string(&mut self) -> Result<String, DataError> {
        Ok(self.read_str_slice()?.to_owned())
    }

    #[inline]
    pub fn read_opt_bytes_slice(&mut self) -> Result<Option<&'a [u8]>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_bytes_slice()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_bytes tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_bytes(&mut self) -> Result<Option<Vec<u8>>, DataError> {
        Ok(self.read_opt_bytes_slice()?.map(<[u8]>::to_vec))
    }

    #[inline]
    pub fn read_opt_str_slice(&mut self) -> Result<Option<&'a str>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str_slice()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_str tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_i64(&mut self) -> Result<Option<i64>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_i64()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_i64 tag {other}"
            ))),
        }
    }

    #[inline]
    pub fn read_opt_u64(&mut self) -> Result<Option<u64>, DataError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            other => Err(DataError::InvalidFrame(format!(
                "invalid opt_u64 tag {other}"
            ))),
        }
    }

    /// Read a collection `count: u32` and validate that `count * min_item_bytes <= remaining()`
    /// before any `Vec::with_capacity(count)` allocation.
    #[inline]
    pub fn read_checked_count(&mut self, min_item_bytes: usize) -> Result<usize, DataError> {
        let count = self.read_u32()? as usize;
        let min_total = count.checked_mul(min_item_bytes).ok_or_else(|| {
            DataError::InvalidFrame(format!("collection count {count} overflows frame bounds"))
        })?;
        if min_total > self.remaining() {
            return Err(DataError::InvalidFrame(format!(
                "collection count {count} requires at least {min_total} bytes, {} remaining",
                self.remaining()
            )));
        }
        Ok(count)
    }

    #[inline]
    pub fn read_blob_id(&mut self) -> Result<BlobId, DataError> {
        let b = self.take(BlobId::WIRE_LEN)?;
        Ok(BlobId::from_bytes(b.try_into().unwrap()))
    }

    /// Ensure all payload bytes were consumed; reject trailing bytes with [`DataError::InvalidFrame`].
    #[inline]
    pub fn finish(self) -> Result<(), DataError> {
        self.inner.finish_exact().map_err(map_bin_err)
    }
}

/// Encode structured error payload per `WIRE_PROTOCOL.md` Section 3.
pub fn encode_error_payload(err: &DataError, w: &mut BinWriter) {
    match err {
        DataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
            msg,
        } => {
            w.write_u64(*requested_seq);
            w.write_u64(*earliest_seq);
            w.write_u64(*tail_seq);
            w.write_str(msg);
        }
        DataError::LockContended {
            current_token,
            expires_at_ms,
            msg,
        } => {
            w.write_u64(*current_token);
            w.write_u64(*expires_at_ms);
            w.write_str(msg);
        }
        DataError::LockExpired {
            expired_at_ms,
            last_token,
            msg,
        } => {
            w.write_u64(*expired_at_ms);
            w.write_u64(*last_token);
            w.write_str(msg);
        }
        DataError::LockTaken {
            current_token,
            current_holder,
            msg,
        } => {
            w.write_u64(*current_token);
            w.write_str(current_holder);
            w.write_str(msg);
        }
        DataError::BoundViolated {
            current_value,
            min_val,
            max_val,
            msg,
        } => {
            w.write_i64(*current_value);
            w.write_opt_i64(*min_val);
            w.write_opt_i64(*max_val);
            w.write_str(msg);
        }
        DataError::NotLeader { leader_addr, msg } => {
            w.write_str(leader_addr);
            w.write_str(msg);
        }
        DataError::InvalidFrame(m)
        | DataError::InvalidArgument(m)
        | DataError::NotFound(m)
        | DataError::KindMismatch(m)
        | DataError::AlreadyExists(m)
        | DataError::LockNotHeld(m)
        | DataError::FutureAlreadyResolved(m)
        | DataError::Unauthorized(m)
        | DataError::CasMismatch(m)
        | DataError::TxConflict(m)
        | DataError::Timeout(m)
        | DataError::Cancelled(m)
        | DataError::InternalError(m)
        | DataError::Draining(m)
        | DataError::FencingTokenStale(m)
        | DataError::Io(m) => {
            w.write_str(m);
        }
    }
}

/// Decode structured error payload per `WIRE_PROTOCOL.md` Section 3.
pub fn decode_error_payload(status: StatusCode, payload: &[u8]) -> DataError {
    let mut r = BinReader::new(payload);
    let res: Result<DataError, DataError> = (|| {
        let err = match status {
            StatusCode::Ok => {
                return Err(DataError::InvalidFrame(
                    "attempted to decode error payload for StatusCode::Ok".into(),
                ));
            }
            StatusCode::InvalidFrame => DataError::InvalidFrame(r.read_string()?),
            StatusCode::InvalidArgument => DataError::InvalidArgument(r.read_string()?),
            StatusCode::NotFound => DataError::NotFound(r.read_string()?),
            StatusCode::KindMismatch => DataError::KindMismatch(r.read_string()?),
            StatusCode::AlreadyExists => DataError::AlreadyExists(r.read_string()?),
            StatusCode::RingLagged => {
                let requested_seq = r.read_u64()?;
                let earliest_seq = r.read_u64()?;
                let tail_seq = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::RingLagged {
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                    msg,
                }
            }
            StatusCode::LockContended => {
                let current_token = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::LockContended {
                    current_token,
                    expires_at_ms,
                    msg,
                }
            }
            StatusCode::LockExpired => {
                let expired_at_ms = r.read_u64()?;
                let last_token = r.read_u64()?;
                let msg = r.read_string()?;
                DataError::LockExpired {
                    expired_at_ms,
                    last_token,
                    msg,
                }
            }
            StatusCode::LockTaken => {
                let current_token = r.read_u64()?;
                let current_holder = r.read_string()?;
                let msg = r.read_string()?;
                DataError::LockTaken {
                    current_token,
                    current_holder,
                    msg,
                }
            }
            StatusCode::LockNotHeld => DataError::LockNotHeld(r.read_string()?),
            StatusCode::FutureAlreadyResolved => DataError::FutureAlreadyResolved(r.read_string()?),
            StatusCode::Unauthorized => DataError::Unauthorized(r.read_string()?),
            StatusCode::CasMismatch => DataError::CasMismatch(r.read_string()?),
            StatusCode::BoundViolated => {
                let current_value = r.read_i64()?;
                let min_val = r.read_opt_i64()?;
                let max_val = r.read_opt_i64()?;
                let msg = r.read_string()?;
                DataError::BoundViolated {
                    current_value,
                    min_val,
                    max_val,
                    msg,
                }
            }
            StatusCode::TxConflict => DataError::TxConflict(r.read_string()?),
            StatusCode::Timeout => DataError::Timeout(r.read_string()?),
            StatusCode::Cancelled => DataError::Cancelled(r.read_string()?),
            StatusCode::NotLeader => {
                let leader_addr = r.read_string()?;
                let msg = r.read_string()?;
                DataError::NotLeader { leader_addr, msg }
            }
            StatusCode::InternalError => DataError::InternalError(r.read_string()?),
            StatusCode::Draining => DataError::Draining(r.read_string()?),
            StatusCode::FencingTokenStale => DataError::FencingTokenStale(r.read_string()?),
        };
        r.finish()?;
        Ok(err)
    })();
    match res {
        Ok(e) => e,
        Err(decode_err) => decode_err,
    }
}
