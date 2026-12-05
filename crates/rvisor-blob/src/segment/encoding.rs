//! Parquet column value encodings and compression codecs.
//!
//! Supports `PLAIN` for `Int64`, `Double`, `Boolean`, and `ByteArray`, plus
//! standard Apache Parquet `DELTA_BINARY_PACKED` (encoding `5`) for `Int64`
//! columns, and `UNCOMPRESSED` (`0`) / `LZ4_RAW` (`7`, via `lz4_flex`) page
//! compression.

use crate::error::BlobError;
use crate::segment::thrift::{
    CODEC_LZ4_RAW, CODEC_UNCOMPRESSED, ENCODING_DELTA_BINARY_PACKED, ENCODING_PLAIN,
    PARQUET_TYPE_BOOLEAN, PARQUET_TYPE_BYTE_ARRAY, PARQUET_TYPE_DOUBLE, PARQUET_TYPE_INT64,
};

const DELTA_BLOCK_SIZE: usize = 128;
const DELTA_MINIBLOCKS_PER_BLOCK: usize = 4;
const DELTA_VALUES_PER_MINIBLOCK: usize = DELTA_BLOCK_SIZE / DELTA_MINIBLOCKS_PER_BLOCK;

const MAX_DELTA_BLOCK_SIZE: usize = 65_536;
const MAX_DELTA_MINIBLOCKS_PER_BLOCK: usize = 1024;
const MAX_DELTA_VALUES: usize = 4 * 1024 * 1024;

/// Supported Parquet physical column types.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ColumnType {
    Int64,
    Double,
    Boolean,
    ByteArray,
}

impl ColumnType {
    pub const fn parquet_type(self) -> i32 {
        match self {
            Self::Int64 => PARQUET_TYPE_INT64,
            Self::Double => PARQUET_TYPE_DOUBLE,
            Self::Boolean => PARQUET_TYPE_BOOLEAN,
            Self::ByteArray => PARQUET_TYPE_BYTE_ARRAY,
        }
    }

    pub const fn from_parquet_type(ty: i32) -> Result<Self, BlobError> {
        match ty {
            PARQUET_TYPE_INT64 => Ok(Self::Int64),
            PARQUET_TYPE_DOUBLE => Ok(Self::Double),
            PARQUET_TYPE_BOOLEAN => Ok(Self::Boolean),
            PARQUET_TYPE_BYTE_ARRAY => Ok(Self::ByteArray),
            other => Err(BlobError::InvalidDiscriminant {
                field: "parquet.type",
                value: other as u64,
            }),
        }
    }
}

/// Integer column encoding choice for `Int64` columns.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum IntEncoding {
    /// Fixed 8-byte little-endian `INT64` (`PLAIN`, encoding `0`).
    Plain,
    /// Block-based delta + zig-zag bitpacking (`DELTA_BINARY_PACKED`, encoding `5`).
    DeltaBinaryPacked,
}

impl IntEncoding {
    pub const fn parquet_encoding(self) -> i32 {
        match self {
            Self::Plain => ENCODING_PLAIN,
            Self::DeltaBinaryPacked => ENCODING_DELTA_BINARY_PACKED,
        }
    }

    pub const fn from_parquet_encoding(enc: i32) -> Result<Self, BlobError> {
        match enc {
            ENCODING_PLAIN => Ok(Self::Plain),
            ENCODING_DELTA_BINARY_PACKED => Ok(Self::DeltaBinaryPacked),
            other => Err(BlobError::InvalidDiscriminant {
                field: "parquet.int_encoding",
                value: other as u64,
            }),
        }
    }
}

/// Page compression codec.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum CompressionCodec {
    /// No compression (`UNCOMPRESSED`, codec `0`).
    Uncompressed,
    /// Raw LZ4 block compression (`LZ4_RAW`, codec `7`).
    Lz4Raw,
}

impl CompressionCodec {
    pub const fn parquet_codec(self) -> i32 {
        match self {
            Self::Uncompressed => CODEC_UNCOMPRESSED,
            Self::Lz4Raw => CODEC_LZ4_RAW,
        }
    }

    pub const fn from_parquet_codec(codec: i32) -> Result<Self, BlobError> {
        match codec {
            CODEC_UNCOMPRESSED => Ok(Self::Uncompressed),
            CODEC_LZ4_RAW => Ok(Self::Lz4Raw),
            other => Err(BlobError::InvalidDiscriminant {
                field: "parquet.compression_codec",
                value: other as u64,
            }),
        }
    }
}

/// Compress a Parquet page payload with `codec`.
pub fn compress_page(codec: CompressionCodec, raw: &[u8]) -> Vec<u8> {
    match codec {
        CompressionCodec::Uncompressed => raw.to_vec(),
        CompressionCodec::Lz4Raw => lz4_flex::block::compress(raw),
    }
}

/// Decompress a Parquet page payload with `codec` into `expected_len` bytes.
pub fn decompress_page(
    codec: CompressionCodec,
    compressed: &[u8],
    expected_len: usize,
) -> Result<Vec<u8>, BlobError> {
    match codec {
        CompressionCodec::Uncompressed => {
            if compressed.len() != expected_len {
                return Err(BlobError::LengthMismatch {
                    expected: expected_len as u64,
                    actual: compressed.len() as u64,
                });
            }
            Ok(compressed.to_vec())
        }
        CompressionCodec::Lz4Raw => {
            let out = lz4_flex::block::decompress(compressed, expected_len)
                .map_err(|e| BlobError::CompressionError(format!("LZ4_RAW decompress: {e}")))?;
            if out.len() != expected_len {
                return Err(BlobError::LengthMismatch {
                    expected: expected_len as u64,
                    actual: out.len() as u64,
                });
            }
            Ok(out)
        }
    }
}

/// Encode `Int64` values with `PLAIN` encoding (8-byte little-endian).
pub fn encode_plain_i64(values: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 8);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode `num_values` `PLAIN`-encoded `Int64` values.
pub fn decode_plain_i64(bytes: &[u8], num_values: usize) -> Result<Vec<i64>, BlobError> {
    let needed = num_values
        .checked_mul(8)
        .ok_or_else(|| BlobError::InvalidFormat("i64 count overflow".into()))?;
    if bytes.len() < needed {
        return Err(BlobError::BufferTooShort {
            expected: needed,
            actual: bytes.len(),
        });
    }
    let mut out = Vec::with_capacity(num_values);
    let (chunks, _) = bytes[..needed].as_chunks::<8>();
    for &chunk in chunks {
        out.push(i64::from_le_bytes(chunk));
    }
    Ok(out)
}

/// Encode `Double` values with `PLAIN` encoding (8-byte IEEE 754 little-endian).
pub fn encode_plain_f64(values: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 8);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode `num_values` `PLAIN`-encoded `Double` values.
pub fn decode_plain_f64(bytes: &[u8], num_values: usize) -> Result<Vec<f64>, BlobError> {
    let needed = num_values
        .checked_mul(8)
        .ok_or_else(|| BlobError::InvalidFormat("f64 count overflow".into()))?;
    if bytes.len() < needed {
        return Err(BlobError::BufferTooShort {
            expected: needed,
            actual: bytes.len(),
        });
    }
    let mut out = Vec::with_capacity(num_values);
    let (chunks, _) = bytes[..needed].as_chunks::<8>();
    for &chunk in chunks {
        out.push(f64::from_le_bytes(chunk));
    }
    Ok(out)
}

/// Encode `Boolean` values with Parquet `PLAIN` encoding (LSB-first bit-packed).
pub fn encode_plain_bool(values: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; values.len().div_ceil(8)];
    for (i, &b) in values.iter().enumerate() {
        if b {
            out[i / 8] |= 1u8 << (i % 8);
        }
    }
    out
}

/// Decode `num_values` `PLAIN`-encoded `Boolean` values.
pub fn decode_plain_bool(bytes: &[u8], num_values: usize) -> Result<Vec<bool>, BlobError> {
    let needed = num_values.div_ceil(8);
    if bytes.len() < needed {
        return Err(BlobError::BufferTooShort {
            expected: needed,
            actual: bytes.len(),
        });
    }
    let mut out = Vec::with_capacity(num_values);
    for i in 0..num_values {
        out.push(((bytes[i / 8] >> (i % 8)) & 1) != 0);
    }
    Ok(out)
}

/// Encode `ByteArray` values with Parquet `PLAIN` encoding (`u32` LE length + bytes).
pub fn encode_plain_byte_array(values: &[Vec<u8>]) -> Result<Vec<u8>, BlobError> {
    let total_bytes: usize = values.iter().map(|v| 4 + v.len()).sum();
    let mut out = Vec::with_capacity(total_bytes);
    for v in values {
        let len = u32::try_from(v.len())
            .map_err(|_| BlobError::InvalidFormat("byte array value exceeds u32".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(v);
    }
    Ok(out)
}

/// Decode `num_values` `PLAIN`-encoded `ByteArray` values.
pub fn decode_plain_byte_array(bytes: &[u8], num_values: usize) -> Result<Vec<Vec<u8>>, BlobError> {
    // Each value requires at least a 4-byte length prefix.
    if num_values > bytes.len() / 4 {
        return Err(BlobError::BufferTooShort {
            expected: num_values.saturating_mul(4),
            actual: bytes.len(),
        });
    }
    let mut out = Vec::with_capacity(num_values);
    let mut pos = 0usize;
    for _ in 0..num_values {
        if pos + 4 > bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: pos + 4,
                actual: bytes.len(),
            });
        }
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().expect("4 bytes")) as usize;
        pos += 4;
        let end = pos
            .checked_add(len)
            .ok_or_else(|| BlobError::InvalidFormat("byte array length overflow".into()))?;
        if end > bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: end,
                actual: bytes.len(),
            });
        }
        out.push(bytes[pos..end].to_vec());
        pos = end;
    }
    Ok(out)
}

/// Encode `Int64` values using standard Apache Parquet `DELTA_BINARY_PACKED` (encoding `5`).
pub fn encode_delta_binary_packed_i64(values: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len().saturating_mul(2).max(16));
    write_uleb128(&mut out, DELTA_BLOCK_SIZE as u64);
    write_uleb128(&mut out, DELTA_MINIBLOCKS_PER_BLOCK as u64);
    write_uleb128(&mut out, values.len() as u64);

    if values.is_empty() {
        write_zigzag_i64(&mut out, 0);
        return out;
    }

    write_zigzag_i64(&mut out, values[0]);
    if values.len() == 1 {
        return out;
    }

    let mut deltas = [0i64; DELTA_BLOCK_SIZE];
    let mut adjusted = [0u64; DELTA_VALUES_PER_MINIBLOCK];
    let mut idx = 1usize;

    while idx < values.len() {
        let block_count = (values.len() - idx).min(DELTA_BLOCK_SIZE);
        let mut min_delta = i64::MAX;
        for (i, slot) in deltas.iter_mut().take(block_count).enumerate() {
            let d = values[idx + i].wrapping_sub(values[idx + i - 1]);
            *slot = d;
            if d < min_delta {
                min_delta = d;
            }
        }
        write_zigzag_i64(&mut out, min_delta);

        let mut bit_widths = [0u8; DELTA_MINIBLOCKS_PER_BLOCK];
        let used_miniblocks = block_count.div_ceil(DELTA_VALUES_PER_MINIBLOCK);
        for (mb, bw_slot) in bit_widths.iter_mut().take(used_miniblocks).enumerate() {
            let start = mb * DELTA_VALUES_PER_MINIBLOCK;
            let end = (start + DELTA_VALUES_PER_MINIBLOCK).min(block_count);
            let mut max_adj = 0u64;
            for &d in &deltas[start..end] {
                let adj = d.wrapping_sub(min_delta) as u64;
                if adj > max_adj {
                    max_adj = adj;
                }
            }
            *bw_slot = if max_adj == 0 {
                0
            } else {
                (64 - max_adj.leading_zeros()) as u8
            };
        }
        out.extend_from_slice(&bit_widths);

        for (mb, &bw) in bit_widths.iter().take(used_miniblocks).enumerate() {
            if bw == 0 {
                continue;
            }
            let start = mb * DELTA_VALUES_PER_MINIBLOCK;
            let end = (start + DELTA_VALUES_PER_MINIBLOCK).min(block_count);
            adjusted.fill(0);
            for (j, &d) in deltas[start..end].iter().enumerate() {
                adjusted[j] = d.wrapping_sub(min_delta) as u64;
            }
            pack_bits_le(&mut out, &adjusted, bw);
        }

        idx += block_count;
    }

    out
}

/// Decode `expected_values` `Int64` values encoded with Parquet `DELTA_BINARY_PACKED`.
pub fn decode_delta_binary_packed_i64(
    bytes: &[u8],
    expected_values: usize,
) -> Result<Vec<i64>, BlobError> {
    if expected_values > MAX_DELTA_VALUES {
        return Err(BlobError::InvalidFormat(format!(
            "DELTA_BINARY_PACKED expected_values {expected_values} exceeds max {MAX_DELTA_VALUES}"
        )));
    }
    let mut pos = 0usize;
    let block_size = usize::try_from(read_uleb128(bytes, &mut pos)?).map_err(|_| {
        BlobError::InvalidFormat("DELTA_BINARY_PACKED block_size exceeds usize".into())
    })?;
    let miniblocks_per_block = usize::try_from(read_uleb128(bytes, &mut pos)?).map_err(|_| {
        BlobError::InvalidFormat("DELTA_BINARY_PACKED miniblocks_per_block exceeds usize".into())
    })?;
    let total_value_count = usize::try_from(read_uleb128(bytes, &mut pos)?).map_err(|_| {
        BlobError::InvalidFormat("DELTA_BINARY_PACKED total_value_count exceeds usize".into())
    })?;
    if block_size > MAX_DELTA_BLOCK_SIZE {
        return Err(BlobError::InvalidFormat(format!(
            "DELTA_BINARY_PACKED block_size {block_size} exceeds max {MAX_DELTA_BLOCK_SIZE}"
        )));
    }
    if miniblocks_per_block > MAX_DELTA_MINIBLOCKS_PER_BLOCK {
        return Err(BlobError::InvalidFormat(format!(
            "DELTA_BINARY_PACKED miniblocks_per_block {miniblocks_per_block} exceeds max {MAX_DELTA_MINIBLOCKS_PER_BLOCK}"
        )));
    }
    if total_value_count > MAX_DELTA_VALUES {
        return Err(BlobError::InvalidFormat(format!(
            "DELTA_BINARY_PACKED total_value_count {total_value_count} exceeds max {MAX_DELTA_VALUES}"
        )));
    }
    let first_value = read_zigzag_i64(bytes, &mut pos)?;

    if block_size == 0
        || !block_size.is_multiple_of(128)
        || miniblocks_per_block == 0
        || !block_size.is_multiple_of(miniblocks_per_block)
    {
        return Err(BlobError::InvalidFormat(format!(
            "invalid DELTA_BINARY_PACKED block geometry: block_size={block_size}, miniblocks={miniblocks_per_block}"
        )));
    }
    let values_per_miniblock = block_size / miniblocks_per_block;
    if !values_per_miniblock.is_multiple_of(8) {
        return Err(BlobError::InvalidFormat(format!(
            "invalid DELTA_BINARY_PACKED values_per_miniblock={values_per_miniblock}"
        )));
    }
    if total_value_count != expected_values {
        return Err(BlobError::LengthMismatch {
            expected: expected_values as u64,
            actual: total_value_count as u64,
        });
    }
    if total_value_count == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(total_value_count);
    out.push(first_value);
    let mut prev = first_value;
    let mut unpacked = vec![0u64; values_per_miniblock];

    while out.len() < total_value_count {
        let min_delta = read_zigzag_i64(bytes, &mut pos)?;
        let bw_end = pos.checked_add(miniblocks_per_block).ok_or_else(|| {
            BlobError::InvalidFormat("DELTA_BINARY_PACKED bit_widths overflow".into())
        })?;
        if bw_end > bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: bw_end,
                actual: bytes.len(),
            });
        }
        let bit_widths = &bytes[pos..bw_end];
        pos = bw_end;

        for &bw in bit_widths {
            if out.len() >= total_value_count {
                break;
            }
            if bw > 64 {
                return Err(BlobError::InvalidFormat(format!(
                    "DELTA_BINARY_PACKED invalid bit width {bw}"
                )));
            }
            let remaining = total_value_count - out.len();
            let take = remaining.min(values_per_miniblock);
            if bw == 0 {
                for _ in 0..take {
                    prev = prev.wrapping_add(min_delta);
                    out.push(prev);
                }
            } else {
                let bit_len = values_per_miniblock
                    .checked_mul(usize::from(bw))
                    .ok_or_else(|| {
                        BlobError::InvalidFormat("DELTA_BINARY_PACKED bit length overflow".into())
                    })?;
                let byte_len = bit_len / 8;
                let end = pos.checked_add(byte_len).ok_or_else(|| {
                    BlobError::InvalidFormat("DELTA_BINARY_PACKED miniblock overflow".into())
                })?;
                if end > bytes.len() {
                    return Err(BlobError::BufferTooShort {
                        expected: end,
                        actual: bytes.len(),
                    });
                }
                unpack_bits_le(&bytes[pos..end], bw, &mut unpacked);
                pos = end;
                for &adj in &unpacked[..take] {
                    let delta = min_delta.wrapping_add(adj as i64);
                    prev = prev.wrapping_add(delta);
                    out.push(prev);
                }
            }
        }
    }

    Ok(out)
}

fn write_uleb128(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_zigzag_i64(out: &mut Vec<u8>, value: i64) {
    let zz = ((value << 1) ^ (value >> 63)) as u64;
    write_uleb128(out, zz);
}

fn read_uleb128(bytes: &[u8], pos: &mut usize) -> Result<u64, BlobError> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        if *pos >= bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: *pos + 1,
                actual: bytes.len(),
            });
        }
        let byte = bytes[*pos];
        *pos += 1;
        let low = u64::from(byte & 0x7f);
        if shift >= 64 || (shift == 63 && low > 1) {
            return Err(BlobError::InvalidFormat("ULEB128 overflow".into()));
        }
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(BlobError::InvalidFormat("ULEB128 exceeded 10 bytes".into()))
}

fn read_zigzag_i64(bytes: &[u8], pos: &mut usize) -> Result<i64, BlobError> {
    let u = read_uleb128(bytes, pos)?;
    Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
}

/// Bit-pack `values` (length a multiple of 8) at `bit_width` bits each in LSB-first order.
fn pack_bits_le(out: &mut Vec<u8>, values: &[u64], bit_width: u8) {
    let bw = u32::from(bit_width);
    if bw == 64 {
        for &v in values {
            out.extend_from_slice(&v.to_le_bytes());
        }
        return;
    }
    let mask = (1u64 << bw) - 1;
    let mut acc: u128 = 0;
    let mut bits_in_acc: u32 = 0;
    for &v in values {
        acc |= u128::from(v & mask) << bits_in_acc;
        bits_in_acc += bw;
        while bits_in_acc >= 8 {
            out.push((acc & 0xff) as u8);
            acc >>= 8;
            bits_in_acc -= 8;
        }
    }
    debug_assert_eq!(bits_in_acc, 0);
}

/// Unpack `dst.len()` values (length a multiple of 8) at `bit_width` bits each from `src`.
fn unpack_bits_le(src: &[u8], bit_width: u8, dst: &mut [u64]) {
    let bw = u32::from(bit_width);
    if bw == 64 {
        let (chunks, _) = src.as_chunks::<8>();
        for (slot, &chunk) in dst.iter_mut().zip(chunks.iter()) {
            *slot = u64::from_le_bytes(chunk);
        }
        return;
    }
    let mask = (1u64 << bw) - 1;
    let mut acc: u128 = 0;
    let mut bits_in_acc: u32 = 0;
    let mut byte_idx = 0usize;
    for slot in dst.iter_mut() {
        while bits_in_acc < bw {
            acc |= u128::from(src[byte_idx]) << bits_in_acc;
            byte_idx += 1;
            bits_in_acc += 8;
        }
        *slot = (acc as u64) & mask;
        acc >>= bw;
        bits_in_acc -= bw;
    }
}
