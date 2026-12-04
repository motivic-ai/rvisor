//! Bounds-checked little-endian binary reader and writer.

use std::fmt;

/// Error returned by [`BinWriter`] and [`BinReader`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BinError {
    /// Input buffer ended before the required number of bytes could be read.
    UnexpectedEof { needed: usize, remaining: usize },
    /// A length-prefixed field exceeded its configured maximum or wire integer range.
    LengthExceeded { len: usize, max: usize },
    /// A boolean byte was neither `0` nor `1`.
    InvalidBool(u8),
    /// A UTF-8 string field contained invalid UTF-8 bytes.
    InvalidUtf8,
    /// Trailing unconsumed bytes remained when [`BinReader::finish_exact`] was called.
    TrailingBytes(usize),
}

impl fmt::Display for BinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof { needed, remaining } => {
                write!(
                    f,
                    "unexpected EOF: needed {needed} bytes, only {remaining} remaining"
                )
            }
            Self::LengthExceeded { len, max } => {
                write!(f, "binary field length {len} exceeds maximum {max}")
            }
            Self::InvalidBool(v) => write!(f, "invalid boolean byte: {v}"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in binary string field"),
            Self::TrailingBytes(n) => write!(f, "unexpected {n} trailing bytes"),
        }
    }
}

impl std::error::Error for BinError {}

/// Little-endian binary encoder wrapping a `Vec<u8>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    /// Create an empty writer.
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Create an empty writer with pre-allocated capacity.
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    /// Current encoded byte length.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether no bytes have been written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Borrow the encoded bytes written so far.
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consume the writer and return the underlying byte buffer.
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    /// Write a `u8`.
    pub fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Write a little-endian `u16`.
    pub fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Write a little-endian `u32`.
    pub fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Write a little-endian `u64`.
    pub fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Write a little-endian `i32`.
    pub fn put_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Write a little-endian `i64`.
    pub fn put_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Write a boolean (`0` for `false`, `1` for `true`).
    pub fn put_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    /// Append raw bytes without a length prefix.
    pub fn put_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Write a `u16`-length-prefixed byte slice.
    pub fn put_len_prefixed_u16(&mut self, bytes: &[u8]) -> Result<(), BinError> {
        let len = u16::try_from(bytes.len()).map_err(|_| BinError::LengthExceeded {
            len: bytes.len(),
            max: u16::MAX as usize,
        })?;
        self.put_u16(len);
        self.put_bytes(bytes);
        Ok(())
    }

    /// Write a `u32`-length-prefixed byte slice.
    pub fn put_len_prefixed_u32(&mut self, bytes: &[u8]) -> Result<(), BinError> {
        let len = u32::try_from(bytes.len()).map_err(|_| BinError::LengthExceeded {
            len: bytes.len(),
            max: u32::MAX as usize,
        })?;
        self.put_u32(len);
        self.put_bytes(bytes);
        Ok(())
    }

    /// Write a `u16`-length-prefixed UTF-8 string.
    pub fn put_str_u16(&mut self, s: &str) -> Result<(), BinError> {
        self.put_len_prefixed_u16(s.as_bytes())
    }

    /// Write a `u32`-length-prefixed UTF-8 string.
    pub fn put_str_u32(&mut self, s: &str) -> Result<(), BinError> {
        self.put_len_prefixed_u32(s.as_bytes())
    }
}

/// Bounds-checked little-endian binary decoder over a borrowed byte slice.
#[derive(Clone, Debug)]
pub struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    /// Create a reader starting at byte offset `0`.
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Number of unread bytes remaining.
    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Current cursor offset in bytes.
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Read a borrowed slice of `len` bytes.
    pub fn get_slice(&mut self, len: usize) -> Result<&'a [u8], BinError> {
        let rem = self.remaining();
        if rem < len {
            return Err(BinError::UnexpectedEof {
                needed: len,
                remaining: rem,
            });
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    /// Read an exact fixed-size byte array `[u8; N]`.
    pub fn get_exact<const N: usize>(&mut self) -> Result<[u8; N], BinError> {
        let slice = self.get_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    /// Read a `u8`.
    pub fn get_u8(&mut self) -> Result<u8, BinError> {
        Ok(self.get_exact::<1>()?[0])
    }

    /// Read a little-endian `u16`.
    pub fn get_u16(&mut self) -> Result<u16, BinError> {
        Ok(u16::from_le_bytes(self.get_exact::<2>()?))
    }

    /// Read a little-endian `u32`.
    pub fn get_u32(&mut self) -> Result<u32, BinError> {
        Ok(u32::from_le_bytes(self.get_exact::<4>()?))
    }

    /// Read a little-endian `u64`.
    pub fn get_u64(&mut self) -> Result<u64, BinError> {
        Ok(u64::from_le_bytes(self.get_exact::<8>()?))
    }

    /// Read a little-endian `i32`.
    pub fn get_i32(&mut self) -> Result<i32, BinError> {
        Ok(i32::from_le_bytes(self.get_exact::<4>()?))
    }

    /// Read a little-endian `i64`.
    pub fn get_i64(&mut self) -> Result<i64, BinError> {
        Ok(i64::from_le_bytes(self.get_exact::<8>()?))
    }

    /// Read a strict boolean byte (`0` or `1`).
    pub fn get_bool(&mut self) -> Result<bool, BinError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(BinError::InvalidBool(other)),
        }
    }

    /// Read a `u16`-length-prefixed byte slice capped at `max` bytes.
    pub fn get_len_prefixed_u16(&mut self, max: usize) -> Result<&'a [u8], BinError> {
        let len = self.get_u16()? as usize;
        if len > max {
            return Err(BinError::LengthExceeded { len, max });
        }
        self.get_slice(len)
    }

    /// Read a `u32`-length-prefixed byte slice capped at `max` bytes.
    pub fn get_len_prefixed_u32(&mut self, max: usize) -> Result<&'a [u8], BinError> {
        let len = self.get_u32()? as usize;
        if len > max {
            return Err(BinError::LengthExceeded { len, max });
        }
        self.get_slice(len)
    }

    /// Read a `u16`-length-prefixed UTF-8 string capped at `max` bytes.
    pub fn get_str_u16(&mut self, max: usize) -> Result<&'a str, BinError> {
        let bytes = self.get_len_prefixed_u16(max)?;
        std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
    }

    /// Read a `u32`-length-prefixed UTF-8 string capped at `max` bytes.
    pub fn get_str_u32(&mut self, max: usize) -> Result<&'a str, BinError> {
        let bytes = self.get_len_prefixed_u32(max)?;
        std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
    }

    /// Verify that all bytes in the buffer have been consumed.
    pub fn finish_exact(self) -> Result<(), BinError> {
        let rem = self.remaining();
        if rem == 0 {
            Ok(())
        } else {
            Err(BinError::TrailingBytes(rem))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_primitives() {
        let mut w = BinWriter::with_capacity(64);
        w.put_u8(0x7f);
        w.put_u16(0x1234);
        w.put_u32(0xdead_beef);
        w.put_u64(0x0123_4567_89ab_cdef);
        w.put_i32(-42);
        w.put_i64(-9_000_000_000);
        w.put_bool(true);
        w.put_bool(false);
        w.put_bytes(b"RV");
        w.put_len_prefixed_u16(b"abc").unwrap();
        w.put_len_prefixed_u32(b"defg").unwrap();
        w.put_str_u16("hello").unwrap();
        w.put_str_u32("world").unwrap();

        let bytes = w.into_vec();
        let mut r = BinReader::new(&bytes);
        assert_eq!(r.get_u8().unwrap(), 0x7f);
        assert_eq!(r.get_u16().unwrap(), 0x1234);
        assert_eq!(r.get_u32().unwrap(), 0xdead_beef);
        assert_eq!(r.get_u64().unwrap(), 0x0123_4567_89ab_cdef);
        assert_eq!(r.get_i32().unwrap(), -42);
        assert_eq!(r.get_i64().unwrap(), -9_000_000_000);
        assert!(r.get_bool().unwrap());
        assert!(!r.get_bool().unwrap());
        assert_eq!(r.get_exact::<2>().unwrap(), *b"RV");
        assert_eq!(r.get_len_prefixed_u16(16).unwrap(), b"abc");
        assert_eq!(r.get_len_prefixed_u32(16).unwrap(), b"defg");
        assert_eq!(r.get_str_u16(16).unwrap(), "hello");
        assert_eq!(r.get_str_u32(16).unwrap(), "world");
        assert_eq!(r.remaining(), 0);
        r.finish_exact().unwrap();
    }

    #[test]
    fn rejects_invalid_inputs() {
        let mut r = BinReader::new(&[2u8]);
        assert_eq!(r.get_bool(), Err(BinError::InvalidBool(2)));

        let mut r = BinReader::new(&[1u8, 2]);
        assert_eq!(
            r.get_u32(),
            Err(BinError::UnexpectedEof {
                needed: 4,
                remaining: 2
            })
        );

        let mut w = BinWriter::new();
        w.put_len_prefixed_u16(&[0xff, 0xfe]).unwrap();
        let bytes = w.into_vec();
        let mut r = BinReader::new(&bytes);
        assert_eq!(r.get_str_u16(10), Err(BinError::InvalidUtf8));

        let mut r = BinReader::new(&bytes);
        assert_eq!(
            r.get_len_prefixed_u16(1),
            Err(BinError::LengthExceeded { len: 2, max: 1 })
        );

        let mut r = BinReader::new(&[1, 2, 3]);
        assert_eq!(r.get_u8().unwrap(), 1);
        assert_eq!(r.finish_exact(), Err(BinError::TrailingBytes(2)));
    }
}
