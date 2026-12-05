//! Minimal Thrift Compact Protocol (`TCompactProtocol`) encoder and decoder for
//! standard Apache Parquet (`PAR1`) metadata structures.
//!
//! All varints, lengths, and list counts are strictly bounds-checked against the
//! remaining input buffer and explicit limits so untrusted or corrupt Parquet
//! footers cannot trigger runaway allocations or panics.

use crate::error::BlobError;

/// Maximum number of elements allowed in any decoded Thrift list.
const MAX_THRIFT_LIST_LEN: usize = 1_000_000;
/// Maximum byte length allowed for any single Thrift binary/string field.
const MAX_THRIFT_BINARY_LEN: usize = 16 * 1024 * 1024;
/// Maximum nesting depth when skipping unknown Thrift structs/collections.
const MAX_THRIFT_SKIP_DEPTH: usize = 32;

// Thrift Compact Protocol field type IDs.
const CT_STOP: u8 = 0;
const CT_BOOLEAN_TRUE: u8 = 1;
const CT_BOOLEAN_FALSE: u8 = 2;
const CT_BYTE: u8 = 3;
const CT_I16: u8 = 4;
const CT_I32: u8 = 5;
const CT_I64: u8 = 6;
const CT_DOUBLE: u8 = 7;
const CT_BINARY: u8 = 8;
const CT_LIST: u8 = 9;
const CT_SET: u8 = 10;
const CT_MAP: u8 = 11;
const CT_STRUCT: u8 = 12;

/// Parquet physical types (`parquet.thrift` `enum Type`).
pub const PARQUET_TYPE_BOOLEAN: i32 = 0;
pub const PARQUET_TYPE_INT64: i32 = 2;
pub const PARQUET_TYPE_DOUBLE: i32 = 5;
pub const PARQUET_TYPE_BYTE_ARRAY: i32 = 6;

/// Parquet field repetition types (`parquet.thrift` `enum FieldRepetitionType`).
pub const REPETITION_REQUIRED: i32 = 0;

/// Parquet converted type `UTF8` (`parquet.thrift` `enum ConvertedType`).
pub const CONVERTED_TYPE_UTF8: i32 = 0;

/// Parquet encodings (`parquet.thrift` `enum Encoding`).
pub const ENCODING_PLAIN: i32 = 0;
pub const ENCODING_RLE: i32 = 3;
pub const ENCODING_DELTA_BINARY_PACKED: i32 = 5;

/// Parquet compression codecs (`parquet.thrift` `enum CompressionCodec`).
pub const CODEC_UNCOMPRESSED: i32 = 0;
pub const CODEC_LZ4_RAW: i32 = 7;

/// Parquet page types (`parquet.thrift` `enum PageType`).
pub const PAGE_TYPE_DATA_PAGE: i32 = 0;
pub const PAGE_TYPE_DATA_PAGE_V2: i32 = 3;

/// Parquet `KeyValue` metadata entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyValue {
    pub key: String,
    pub value: Option<String>,
}

/// Parquet `Statistics` struct (column-chunk or data-page min/max statistics).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Statistics {
    pub null_count: Option<i64>,
    pub distinct_count: Option<i64>,
    pub max_value: Option<Vec<u8>>,
    pub min_value: Option<Vec<u8>>,
}

/// Parquet `SchemaElement` struct.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SchemaElement {
    pub physical_type: Option<i32>,
    pub type_length: Option<i32>,
    pub repetition_type: Option<i32>,
    pub name: String,
    pub num_children: Option<i32>,
    pub converted_type: Option<i32>,
}

/// Parquet `DataPageHeader` (v1) struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataPageHeader {
    pub num_values: i32,
    pub encoding: i32,
    pub definition_level_encoding: i32,
    pub repetition_level_encoding: i32,
    pub statistics: Option<Statistics>,
}

/// Parquet `DataPageHeaderV2` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataPageHeaderV2 {
    pub num_values: i32,
    pub num_nulls: i32,
    pub num_rows: i32,
    pub encoding: i32,
    pub definition_levels_byte_length: i32,
    pub repetition_levels_byte_length: i32,
    pub is_compressed: bool,
    pub statistics: Option<Statistics>,
}

/// Parquet `PageHeader` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageHeader {
    pub page_type: i32,
    pub uncompressed_page_size: i32,
    pub compressed_page_size: i32,
    pub crc: Option<i32>,
    pub data_page_header: Option<DataPageHeader>,
    pub data_page_header_v2: Option<DataPageHeaderV2>,
}

/// Parquet `ColumnMetaData` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnMetaData {
    pub physical_type: i32,
    pub encodings: Vec<i32>,
    pub path_in_schema: Vec<String>,
    pub codec: i32,
    pub num_values: i64,
    pub total_uncompressed_size: i64,
    pub total_compressed_size: i64,
    pub key_value_metadata: Vec<KeyValue>,
    pub data_page_offset: i64,
    pub index_page_offset: Option<i64>,
    pub dictionary_page_offset: Option<i64>,
    pub statistics: Option<Statistics>,
}

/// Parquet `ColumnChunk` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnChunk {
    pub file_path: Option<String>,
    pub file_offset: i64,
    pub meta_data: Option<ColumnMetaData>,
}

/// Parquet `RowGroup` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RowGroup {
    pub columns: Vec<ColumnChunk>,
    pub total_byte_size: i64,
    pub num_rows: i64,
    pub file_offset: Option<i64>,
    pub total_compressed_size: Option<i64>,
    pub ordinal: Option<i16>,
}

/// Parquet `FileMetaData` struct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileMetaData {
    pub version: i32,
    pub schema: Vec<SchemaElement>,
    pub num_rows: i64,
    pub row_groups: Vec<RowGroup>,
    pub key_value_metadata: Vec<KeyValue>,
    pub created_by: Option<String>,
}

/// Thrift Compact Protocol writer.
#[derive(Default)]
pub struct CompactWriter {
    buf: Vec<u8>,
}

impl CompactWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    fn write_uvarint(&mut self, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn write_zigzag_i32(&mut self, value: i32) {
        let zz = ((value << 1) ^ (value >> 31)) as u32;
        self.write_uvarint(u64::from(zz));
    }

    fn write_zigzag_i64(&mut self, value: i64) {
        let zz = ((value << 1) ^ (value >> 63)) as u64;
        self.write_uvarint(zz);
    }

    fn write_field_header(&mut self, last_field_id: &mut i16, field_id: i16, type_id: u8) {
        let delta = i32::from(field_id) - i32::from(*last_field_id);
        if (1..=15).contains(&delta) {
            self.buf.push(((delta as u8) << 4) | (type_id & 0x0f));
        } else {
            self.buf.push(type_id & 0x0f);
            self.write_zigzag_i32(i32::from(field_id));
        }
        *last_field_id = field_id;
    }

    fn write_stop(&mut self) {
        self.buf.push(CT_STOP);
    }

    fn write_bool_field(&mut self, last_id: &mut i16, field_id: i16, value: bool) {
        let ty = if value {
            CT_BOOLEAN_TRUE
        } else {
            CT_BOOLEAN_FALSE
        };
        self.write_field_header(last_id, field_id, ty);
    }

    fn write_i16_field(&mut self, last_id: &mut i16, field_id: i16, value: i16) {
        self.write_field_header(last_id, field_id, CT_I16);
        self.write_zigzag_i32(i32::from(value));
    }

    fn write_i32_field(&mut self, last_id: &mut i16, field_id: i16, value: i32) {
        self.write_field_header(last_id, field_id, CT_I32);
        self.write_zigzag_i32(value);
    }

    fn write_i64_field(&mut self, last_id: &mut i16, field_id: i16, value: i64) {
        self.write_field_header(last_id, field_id, CT_I64);
        self.write_zigzag_i64(value);
    }

    fn write_binary_value(&mut self, bytes: &[u8]) {
        self.write_uvarint(bytes.len() as u64);
        self.buf.extend_from_slice(bytes);
    }

    fn write_binary_field(&mut self, last_id: &mut i16, field_id: i16, bytes: &[u8]) {
        self.write_field_header(last_id, field_id, CT_BINARY);
        self.write_binary_value(bytes);
    }

    fn write_list_header(&mut self, elem_type: u8, len: usize) {
        if len < 15 {
            self.buf.push(((len as u8) << 4) | (elem_type & 0x0f));
        } else {
            self.buf.push(0xf0 | (elem_type & 0x0f));
            self.write_uvarint(len as u64);
        }
    }

    pub fn write_key_value(&mut self, kv: &KeyValue) {
        let mut last = 0i16;
        self.write_binary_field(&mut last, 1, kv.key.as_bytes());
        if let Some(ref val) = kv.value {
            self.write_binary_field(&mut last, 2, val.as_bytes());
        }
        self.write_stop();
    }

    pub fn write_statistics(&mut self, stats: &Statistics) {
        let mut last = 0i16;
        if let Some(nc) = stats.null_count {
            self.write_i64_field(&mut last, 3, nc);
        }
        if let Some(dc) = stats.distinct_count {
            self.write_i64_field(&mut last, 4, dc);
        }
        if let Some(ref max_v) = stats.max_value {
            self.write_binary_field(&mut last, 5, max_v);
        }
        if let Some(ref min_v) = stats.min_value {
            self.write_binary_field(&mut last, 6, min_v);
        }
        self.write_stop();
    }

    pub fn write_schema_element(&mut self, elem: &SchemaElement) {
        let mut last = 0i16;
        if let Some(pt) = elem.physical_type {
            self.write_i32_field(&mut last, 1, pt);
        }
        if let Some(tl) = elem.type_length {
            self.write_i32_field(&mut last, 2, tl);
        }
        if let Some(rt) = elem.repetition_type {
            self.write_i32_field(&mut last, 3, rt);
        }
        self.write_binary_field(&mut last, 4, elem.name.as_bytes());
        if let Some(nc) = elem.num_children {
            self.write_i32_field(&mut last, 5, nc);
        }
        if let Some(ct) = elem.converted_type {
            self.write_i32_field(&mut last, 6, ct);
        }
        self.write_stop();
    }

    pub fn write_data_page_header(&mut self, hdr: &DataPageHeader) {
        let mut last = 0i16;
        self.write_i32_field(&mut last, 1, hdr.num_values);
        self.write_i32_field(&mut last, 2, hdr.encoding);
        self.write_i32_field(&mut last, 3, hdr.definition_level_encoding);
        self.write_i32_field(&mut last, 4, hdr.repetition_level_encoding);
        if let Some(ref stats) = hdr.statistics {
            self.write_field_header(&mut last, 5, CT_STRUCT);
            self.write_statistics(stats);
        }
        self.write_stop();
    }

    pub fn write_data_page_header_v2(&mut self, hdr: &DataPageHeaderV2) {
        let mut last = 0i16;
        self.write_i32_field(&mut last, 1, hdr.num_values);
        self.write_i32_field(&mut last, 2, hdr.num_nulls);
        self.write_i32_field(&mut last, 3, hdr.num_rows);
        self.write_i32_field(&mut last, 4, hdr.encoding);
        self.write_i32_field(&mut last, 5, hdr.definition_levels_byte_length);
        self.write_i32_field(&mut last, 6, hdr.repetition_levels_byte_length);
        self.write_bool_field(&mut last, 7, hdr.is_compressed);
        if let Some(ref stats) = hdr.statistics {
            self.write_field_header(&mut last, 8, CT_STRUCT);
            self.write_statistics(stats);
        }
        self.write_stop();
    }

    pub fn write_page_header(&mut self, hdr: &PageHeader) {
        let mut last = 0i16;
        self.write_i32_field(&mut last, 1, hdr.page_type);
        self.write_i32_field(&mut last, 2, hdr.uncompressed_page_size);
        self.write_i32_field(&mut last, 3, hdr.compressed_page_size);
        if let Some(crc) = hdr.crc {
            self.write_i32_field(&mut last, 4, crc);
        }
        if let Some(ref dph) = hdr.data_page_header {
            self.write_field_header(&mut last, 5, CT_STRUCT);
            self.write_data_page_header(dph);
        }
        if let Some(ref dph2) = hdr.data_page_header_v2 {
            self.write_field_header(&mut last, 8, CT_STRUCT);
            self.write_data_page_header_v2(dph2);
        }
        self.write_stop();
    }

    pub fn write_column_meta_data(&mut self, meta: &ColumnMetaData) {
        let mut last = 0i16;
        self.write_i32_field(&mut last, 1, meta.physical_type);

        self.write_field_header(&mut last, 2, CT_LIST);
        self.write_list_header(CT_I32, meta.encodings.len());
        for &enc in &meta.encodings {
            self.write_zigzag_i32(enc);
        }

        self.write_field_header(&mut last, 3, CT_LIST);
        self.write_list_header(CT_BINARY, meta.path_in_schema.len());
        for p in &meta.path_in_schema {
            self.write_binary_value(p.as_bytes());
        }

        self.write_i32_field(&mut last, 4, meta.codec);
        self.write_i64_field(&mut last, 5, meta.num_values);
        self.write_i64_field(&mut last, 6, meta.total_uncompressed_size);
        self.write_i64_field(&mut last, 7, meta.total_compressed_size);

        if !meta.key_value_metadata.is_empty() {
            self.write_field_header(&mut last, 8, CT_LIST);
            self.write_list_header(CT_STRUCT, meta.key_value_metadata.len());
            for kv in &meta.key_value_metadata {
                self.write_key_value(kv);
            }
        }

        self.write_i64_field(&mut last, 9, meta.data_page_offset);
        if let Some(off) = meta.index_page_offset {
            self.write_i64_field(&mut last, 10, off);
        }
        if let Some(off) = meta.dictionary_page_offset {
            self.write_i64_field(&mut last, 11, off);
        }
        if let Some(ref stats) = meta.statistics {
            self.write_field_header(&mut last, 12, CT_STRUCT);
            self.write_statistics(stats);
        }
        self.write_stop();
    }

    pub fn write_column_chunk(&mut self, chunk: &ColumnChunk) {
        let mut last = 0i16;
        if let Some(ref fp) = chunk.file_path {
            self.write_binary_field(&mut last, 1, fp.as_bytes());
        }
        self.write_i64_field(&mut last, 2, chunk.file_offset);
        if let Some(ref meta) = chunk.meta_data {
            self.write_field_header(&mut last, 3, CT_STRUCT);
            self.write_column_meta_data(meta);
        }
        self.write_stop();
    }

    pub fn write_row_group(&mut self, rg: &RowGroup) {
        let mut last = 0i16;
        self.write_field_header(&mut last, 1, CT_LIST);
        self.write_list_header(CT_STRUCT, rg.columns.len());
        for col in &rg.columns {
            self.write_column_chunk(col);
        }
        self.write_i64_field(&mut last, 2, rg.total_byte_size);
        self.write_i64_field(&mut last, 3, rg.num_rows);
        if let Some(off) = rg.file_offset {
            self.write_i64_field(&mut last, 5, off);
        }
        if let Some(comp) = rg.total_compressed_size {
            self.write_i64_field(&mut last, 6, comp);
        }
        if let Some(ord) = rg.ordinal {
            self.write_i16_field(&mut last, 7, ord);
        }
        self.write_stop();
    }

    pub fn write_file_meta_data(&mut self, fmd: &FileMetaData) {
        let mut last = 0i16;
        self.write_i32_field(&mut last, 1, fmd.version);

        self.write_field_header(&mut last, 2, CT_LIST);
        self.write_list_header(CT_STRUCT, fmd.schema.len());
        for elem in &fmd.schema {
            self.write_schema_element(elem);
        }

        self.write_i64_field(&mut last, 3, fmd.num_rows);

        self.write_field_header(&mut last, 4, CT_LIST);
        self.write_list_header(CT_STRUCT, fmd.row_groups.len());
        for rg in &fmd.row_groups {
            self.write_row_group(rg);
        }

        if !fmd.key_value_metadata.is_empty() {
            self.write_field_header(&mut last, 5, CT_LIST);
            self.write_list_header(CT_STRUCT, fmd.key_value_metadata.len());
            for kv in &fmd.key_value_metadata {
                self.write_key_value(kv);
            }
        }

        if let Some(ref created_by) = fmd.created_by {
            self.write_binary_field(&mut last, 6, created_by.as_bytes());
        }
        self.write_stop();
    }
}

/// Thrift Compact Protocol reader with strict bounds checking.
pub struct CompactReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CompactReader<'a> {
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub const fn position(&self) -> usize {
        self.pos
    }

    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn read_u8(&mut self) -> Result<u8, BlobError> {
        if self.pos >= self.buf.len() {
            return Err(BlobError::BufferTooShort {
                expected: self.pos + 1,
                actual: self.buf.len(),
            });
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], BlobError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| BlobError::InvalidFormat("thrift slice length overflow".into()))?;
        if end > self.buf.len() {
            return Err(BlobError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_uvarint(&mut self, max_bytes: usize) -> Result<u64, BlobError> {
        let mut result = 0u64;
        let mut shift = 0u32;
        for _ in 0..max_bytes {
            let byte = self.read_u8()?;
            let low = u64::from(byte & 0x7f);
            if shift >= 64 || (shift == 63 && low > 1) {
                return Err(BlobError::InvalidFormat("thrift varint overflow".into()));
            }
            result |= low << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(BlobError::InvalidFormat(
            "thrift varint exceeded maximum length".into(),
        ))
    }

    fn read_zigzag_i16(&mut self) -> Result<i16, BlobError> {
        let v = self.read_zigzag_i32()?;
        i16::try_from(v)
            .map_err(|_| BlobError::InvalidFormat(format!("thrift i16 out of range: {v}")))
    }

    fn read_zigzag_i32(&mut self) -> Result<i32, BlobError> {
        let u = self.read_uvarint(5)?;
        let u32_val = u32::try_from(u)
            .map_err(|_| BlobError::InvalidFormat("thrift i32 varint overflow".into()))?;
        Ok(((u32_val >> 1) as i32) ^ -((u32_val & 1) as i32))
    }

    fn read_zigzag_i64(&mut self) -> Result<i64, BlobError> {
        let u = self.read_uvarint(10)?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }

    fn read_binary(&mut self) -> Result<Vec<u8>, BlobError> {
        let len_u64 = self.read_uvarint(5)?;
        let len = usize::try_from(len_u64)
            .map_err(|_| BlobError::InvalidFormat("thrift binary length overflow".into()))?;
        if len > MAX_THRIFT_BINARY_LEN {
            return Err(BlobError::InvalidFormat(format!(
                "thrift binary length {len} exceeds limit {MAX_THRIFT_BINARY_LEN}"
            )));
        }
        Ok(self.read_slice(len)?.to_vec())
    }

    fn read_string(&mut self) -> Result<String, BlobError> {
        let bytes = self.read_binary()?;
        String::from_utf8(bytes)
            .map_err(|_| BlobError::InvalidFormat("thrift string is not valid UTF-8".into()))
    }

    /// Read next field header; returns `Ok(None)` on `CT_STOP`.
    fn read_field_header(
        &mut self,
        last_field_id: &mut i16,
    ) -> Result<Option<(i16, u8)>, BlobError> {
        let byte = self.read_u8()?;
        if byte == CT_STOP {
            return Ok(None);
        }
        let type_id = byte & 0x0f;
        let delta = (byte >> 4) & 0x0f;
        let field_id = if delta == 0 {
            self.read_zigzag_i16()?
        } else {
            last_field_id
                .checked_add(i16::from(delta))
                .ok_or_else(|| BlobError::InvalidFormat("thrift field id overflow".into()))?
        };
        *last_field_id = field_id;
        Ok(Some((field_id, type_id)))
    }

    fn read_list_header(&mut self) -> Result<(u8, usize), BlobError> {
        let byte = self.read_u8()?;
        let elem_type = byte & 0x0f;
        let size_nibble = (byte >> 4) & 0x0f;
        let len = if size_nibble < 15 {
            usize::from(size_nibble)
        } else {
            let n = self.read_uvarint(5)?;
            usize::try_from(n)
                .map_err(|_| BlobError::InvalidFormat("thrift list length overflow".into()))?
        };
        if len > MAX_THRIFT_LIST_LEN {
            return Err(BlobError::InvalidFormat(format!(
                "thrift list length {len} exceeds limit {MAX_THRIFT_LIST_LEN}"
            )));
        }
        // Every list element consumes at least 1 byte in TCompactProtocol.
        if len > self.remaining() {
            return Err(BlobError::BufferTooShort {
                expected: self.pos.saturating_add(len),
                actual: self.buf.len(),
            });
        }
        Ok((elem_type, len))
    }

    fn skip_field(&mut self, type_id: u8, depth: usize) -> Result<(), BlobError> {
        if depth > MAX_THRIFT_SKIP_DEPTH {
            return Err(BlobError::InvalidFormat(
                "thrift nesting depth exceeded".into(),
            ));
        }
        match type_id {
            CT_BOOLEAN_TRUE | CT_BOOLEAN_FALSE => Ok(()),
            CT_BYTE => {
                let _ = self.read_u8()?;
                Ok(())
            }
            CT_I16 => {
                let _ = self.read_zigzag_i16()?;
                Ok(())
            }
            CT_I32 => {
                let _ = self.read_zigzag_i32()?;
                Ok(())
            }
            CT_I64 => {
                let _ = self.read_zigzag_i64()?;
                Ok(())
            }
            CT_DOUBLE => {
                let _ = self.read_slice(8)?;
                Ok(())
            }
            CT_BINARY => {
                let _ = self.read_binary()?;
                Ok(())
            }
            CT_LIST | CT_SET => {
                let (elem_ty, len) = self.read_list_header()?;
                for _ in 0..len {
                    self.skip_collection_elem(elem_ty, depth + 1)?;
                }
                Ok(())
            }
            CT_MAP => {
                let len_u64 = self.read_uvarint(5)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_| BlobError::InvalidFormat("thrift map length overflow".into()))?;
                if len > MAX_THRIFT_LIST_LEN {
                    return Err(BlobError::InvalidFormat(format!(
                        "thrift map length {len} exceeds limit {MAX_THRIFT_LIST_LEN}"
                    )));
                }
                if len == 0 {
                    return Ok(());
                }
                let kv_types = self.read_u8()?;
                let k_ty = (kv_types >> 4) & 0x0f;
                let v_ty = kv_types & 0x0f;
                for _ in 0..len {
                    self.skip_collection_elem(k_ty, depth + 1)?;
                    self.skip_collection_elem(v_ty, depth + 1)?;
                }
                Ok(())
            }
            CT_STRUCT => {
                let mut last = 0i16;
                while let Some((_fid, fty)) = self.read_field_header(&mut last)? {
                    self.skip_field(fty, depth + 1)?;
                }
                Ok(())
            }
            other => Err(BlobError::InvalidFormat(format!(
                "unknown thrift compact type id {other}"
            ))),
        }
    }

    fn skip_collection_elem(&mut self, elem_type: u8, depth: usize) -> Result<(), BlobError> {
        match elem_type {
            CT_BOOLEAN_TRUE | CT_BOOLEAN_FALSE => {
                let _ = self.read_u8()?;
                Ok(())
            }
            other => self.skip_field(other, depth),
        }
    }

    pub fn read_key_value(&mut self) -> Result<KeyValue, BlobError> {
        let mut last = 0i16;
        let mut key: Option<String> = None;
        let mut value: Option<String> = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_BINARY) => key = Some(self.read_string()?),
                (2, CT_BINARY) => value = Some(self.read_string()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        let key = key.ok_or_else(|| BlobError::InvalidFormat("KeyValue missing key".into()))?;
        Ok(KeyValue { key, value })
    }

    pub fn read_statistics(&mut self) -> Result<Statistics, BlobError> {
        let mut last = 0i16;
        let mut stats = Statistics::default();
        let mut legacy_max: Option<Vec<u8>> = None;
        let mut legacy_min: Option<Vec<u8>> = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_BINARY) => legacy_max = Some(self.read_binary()?),
                (2, CT_BINARY) => legacy_min = Some(self.read_binary()?),
                (3, CT_I64) => stats.null_count = Some(self.read_zigzag_i64()?),
                (4, CT_I64) => stats.distinct_count = Some(self.read_zigzag_i64()?),
                (5, CT_BINARY) => stats.max_value = Some(self.read_binary()?),
                (6, CT_BINARY) => stats.min_value = Some(self.read_binary()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        if stats.max_value.is_none() {
            stats.max_value = legacy_max;
        }
        if stats.min_value.is_none() {
            stats.min_value = legacy_min;
        }
        Ok(stats)
    }

    pub fn read_schema_element(&mut self) -> Result<SchemaElement, BlobError> {
        let mut last = 0i16;
        let mut elem = SchemaElement::default();
        let mut has_name = false;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => elem.physical_type = Some(self.read_zigzag_i32()?),
                (2, CT_I32) => elem.type_length = Some(self.read_zigzag_i32()?),
                (3, CT_I32) => elem.repetition_type = Some(self.read_zigzag_i32()?),
                (4, CT_BINARY) => {
                    elem.name = self.read_string()?;
                    has_name = true;
                }
                (5, CT_I32) => elem.num_children = Some(self.read_zigzag_i32()?),
                (6, CT_I32) => elem.converted_type = Some(self.read_zigzag_i32()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        if !has_name {
            return Err(BlobError::InvalidFormat(
                "SchemaElement missing name".into(),
            ));
        }
        Ok(elem)
    }

    pub fn read_data_page_header(&mut self) -> Result<DataPageHeader, BlobError> {
        let mut last = 0i16;
        let mut num_values = None;
        let mut encoding = None;
        let mut def_enc = None;
        let mut rep_enc = None;
        let mut statistics = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => num_values = Some(self.read_zigzag_i32()?),
                (2, CT_I32) => encoding = Some(self.read_zigzag_i32()?),
                (3, CT_I32) => def_enc = Some(self.read_zigzag_i32()?),
                (4, CT_I32) => rep_enc = Some(self.read_zigzag_i32()?),
                (5, CT_STRUCT) => statistics = Some(self.read_statistics()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        Ok(DataPageHeader {
            num_values: num_values.ok_or_else(|| {
                BlobError::InvalidFormat("DataPageHeader missing num_values".into())
            })?,
            encoding: encoding.ok_or_else(|| {
                BlobError::InvalidFormat("DataPageHeader missing encoding".into())
            })?,
            definition_level_encoding: def_enc.unwrap_or(ENCODING_RLE),
            repetition_level_encoding: rep_enc.unwrap_or(ENCODING_RLE),
            statistics,
        })
    }

    pub fn read_data_page_header_v2(&mut self) -> Result<DataPageHeaderV2, BlobError> {
        let mut last = 0i16;
        let mut num_values = None;
        let mut num_nulls = 0i32;
        let mut num_rows = None;
        let mut encoding = None;
        let mut def_len = 0i32;
        let mut rep_len = 0i32;
        let mut is_compressed = true;
        let mut statistics = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => num_values = Some(self.read_zigzag_i32()?),
                (2, CT_I32) => num_nulls = self.read_zigzag_i32()?,
                (3, CT_I32) => num_rows = Some(self.read_zigzag_i32()?),
                (4, CT_I32) => encoding = Some(self.read_zigzag_i32()?),
                (5, CT_I32) => def_len = self.read_zigzag_i32()?,
                (6, CT_I32) => rep_len = self.read_zigzag_i32()?,
                (7, CT_BOOLEAN_TRUE) => is_compressed = true,
                (7, CT_BOOLEAN_FALSE) => is_compressed = false,
                (8, CT_STRUCT) => statistics = Some(self.read_statistics()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        let num_values = num_values.ok_or_else(|| {
            BlobError::InvalidFormat("DataPageHeaderV2 missing num_values".into())
        })?;
        Ok(DataPageHeaderV2 {
            num_values,
            num_nulls,
            num_rows: num_rows.unwrap_or(num_values),
            encoding: encoding.ok_or_else(|| {
                BlobError::InvalidFormat("DataPageHeaderV2 missing encoding".into())
            })?,
            definition_levels_byte_length: def_len,
            repetition_levels_byte_length: rep_len,
            is_compressed,
            statistics,
        })
    }

    pub fn read_page_header(&mut self) -> Result<PageHeader, BlobError> {
        let mut last = 0i16;
        let mut page_type = None;
        let mut uncompressed_page_size = None;
        let mut compressed_page_size = None;
        let mut crc = None;
        let mut data_page_header = None;
        let mut data_page_header_v2 = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => page_type = Some(self.read_zigzag_i32()?),
                (2, CT_I32) => uncompressed_page_size = Some(self.read_zigzag_i32()?),
                (3, CT_I32) => compressed_page_size = Some(self.read_zigzag_i32()?),
                (4, CT_I32) => crc = Some(self.read_zigzag_i32()?),
                (5, CT_STRUCT) => data_page_header = Some(self.read_data_page_header()?),
                (8, CT_STRUCT) => data_page_header_v2 = Some(self.read_data_page_header_v2()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        Ok(PageHeader {
            page_type: page_type
                .ok_or_else(|| BlobError::InvalidFormat("PageHeader missing type".into()))?,
            uncompressed_page_size: uncompressed_page_size.ok_or_else(|| {
                BlobError::InvalidFormat("PageHeader missing uncompressed_page_size".into())
            })?,
            compressed_page_size: compressed_page_size.ok_or_else(|| {
                BlobError::InvalidFormat("PageHeader missing compressed_page_size".into())
            })?,
            crc,
            data_page_header,
            data_page_header_v2,
        })
    }

    pub fn read_column_meta_data(&mut self) -> Result<ColumnMetaData, BlobError> {
        let mut last = 0i16;
        let mut physical_type = None;
        let mut encodings = Vec::new();
        let mut path_in_schema = Vec::new();
        let mut codec = None;
        let mut num_values = None;
        let mut total_uncompressed_size = None;
        let mut total_compressed_size = None;
        let mut key_value_metadata = Vec::new();
        let mut data_page_offset = None;
        let mut index_page_offset = None;
        let mut dictionary_page_offset = None;
        let mut statistics = None;

        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => physical_type = Some(self.read_zigzag_i32()?),
                (2, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_I32 {
                        return Err(BlobError::InvalidFormat(
                            "ColumnMetaData.encodings element type must be I32".into(),
                        ));
                    }
                    encodings = Vec::with_capacity(len);
                    for _ in 0..len {
                        encodings.push(self.read_zigzag_i32()?);
                    }
                }
                (3, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_BINARY {
                        return Err(BlobError::InvalidFormat(
                            "ColumnMetaData.path_in_schema element type must be BINARY".into(),
                        ));
                    }
                    path_in_schema = Vec::with_capacity(len);
                    for _ in 0..len {
                        path_in_schema.push(self.read_string()?);
                    }
                }
                (4, CT_I32) => codec = Some(self.read_zigzag_i32()?),
                (5, CT_I64) => num_values = Some(self.read_zigzag_i64()?),
                (6, CT_I64) => total_uncompressed_size = Some(self.read_zigzag_i64()?),
                (7, CT_I64) => total_compressed_size = Some(self.read_zigzag_i64()?),
                (8, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_STRUCT {
                        return Err(BlobError::InvalidFormat(
                            "ColumnMetaData.key_value_metadata element type must be STRUCT".into(),
                        ));
                    }
                    key_value_metadata = Vec::with_capacity(len);
                    for _ in 0..len {
                        key_value_metadata.push(self.read_key_value()?);
                    }
                }
                (9, CT_I64) => data_page_offset = Some(self.read_zigzag_i64()?),
                (10, CT_I64) => index_page_offset = Some(self.read_zigzag_i64()?),
                (11, CT_I64) => dictionary_page_offset = Some(self.read_zigzag_i64()?),
                (12, CT_STRUCT) => statistics = Some(self.read_statistics()?),
                _ => self.skip_field(fty, 0)?,
            }
        }

        Ok(ColumnMetaData {
            physical_type: physical_type
                .ok_or_else(|| BlobError::InvalidFormat("ColumnMetaData missing type".into()))?,
            encodings,
            path_in_schema,
            codec: codec
                .ok_or_else(|| BlobError::InvalidFormat("ColumnMetaData missing codec".into()))?,
            num_values: num_values.ok_or_else(|| {
                BlobError::InvalidFormat("ColumnMetaData missing num_values".into())
            })?,
            total_uncompressed_size: total_uncompressed_size.ok_or_else(|| {
                BlobError::InvalidFormat("ColumnMetaData missing total_uncompressed_size".into())
            })?,
            total_compressed_size: total_compressed_size.ok_or_else(|| {
                BlobError::InvalidFormat("ColumnMetaData missing total_compressed_size".into())
            })?,
            key_value_metadata,
            data_page_offset: data_page_offset.ok_or_else(|| {
                BlobError::InvalidFormat("ColumnMetaData missing data_page_offset".into())
            })?,
            index_page_offset,
            dictionary_page_offset,
            statistics,
        })
    }

    pub fn read_column_chunk(&mut self) -> Result<ColumnChunk, BlobError> {
        let mut last = 0i16;
        let mut file_path = None;
        let mut file_offset = None;
        let mut meta_data = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_BINARY) => file_path = Some(self.read_string()?),
                (2, CT_I64) => file_offset = Some(self.read_zigzag_i64()?),
                (3, CT_STRUCT) => meta_data = Some(self.read_column_meta_data()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        Ok(ColumnChunk {
            file_path,
            file_offset: file_offset.ok_or_else(|| {
                BlobError::InvalidFormat("ColumnChunk missing file_offset".into())
            })?,
            meta_data,
        })
    }

    pub fn read_row_group(&mut self) -> Result<RowGroup, BlobError> {
        let mut last = 0i16;
        let mut columns = Vec::new();
        let mut total_byte_size = None;
        let mut num_rows = None;
        let mut file_offset = None;
        let mut total_compressed_size = None;
        let mut ordinal = None;
        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_STRUCT {
                        return Err(BlobError::InvalidFormat(
                            "RowGroup.columns element type must be STRUCT".into(),
                        ));
                    }
                    columns = Vec::with_capacity(len);
                    for _ in 0..len {
                        columns.push(self.read_column_chunk()?);
                    }
                }
                (2, CT_I64) => total_byte_size = Some(self.read_zigzag_i64()?),
                (3, CT_I64) => num_rows = Some(self.read_zigzag_i64()?),
                (5, CT_I64) => file_offset = Some(self.read_zigzag_i64()?),
                (6, CT_I64) => total_compressed_size = Some(self.read_zigzag_i64()?),
                (7, CT_I16) => ordinal = Some(self.read_zigzag_i16()?),
                _ => self.skip_field(fty, 0)?,
            }
        }
        Ok(RowGroup {
            columns,
            total_byte_size: total_byte_size.ok_or_else(|| {
                BlobError::InvalidFormat("RowGroup missing total_byte_size".into())
            })?,
            num_rows: num_rows
                .ok_or_else(|| BlobError::InvalidFormat("RowGroup missing num_rows".into()))?,
            file_offset,
            total_compressed_size,
            ordinal,
        })
    }

    pub fn read_file_meta_data(&mut self) -> Result<FileMetaData, BlobError> {
        let mut last = 0i16;
        let mut version = None;
        let mut schema = Vec::new();
        let mut num_rows = None;
        let mut row_groups = Vec::new();
        let mut key_value_metadata = Vec::new();
        let mut created_by = None;

        while let Some((fid, fty)) = self.read_field_header(&mut last)? {
            match (fid, fty) {
                (1, CT_I32) => version = Some(self.read_zigzag_i32()?),
                (2, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_STRUCT {
                        return Err(BlobError::InvalidFormat(
                            "FileMetaData.schema element type must be STRUCT".into(),
                        ));
                    }
                    schema = Vec::with_capacity(len);
                    for _ in 0..len {
                        schema.push(self.read_schema_element()?);
                    }
                }
                (3, CT_I64) => num_rows = Some(self.read_zigzag_i64()?),
                (4, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_STRUCT {
                        return Err(BlobError::InvalidFormat(
                            "FileMetaData.row_groups element type must be STRUCT".into(),
                        ));
                    }
                    row_groups = Vec::with_capacity(len);
                    for _ in 0..len {
                        row_groups.push(self.read_row_group()?);
                    }
                }
                (5, CT_LIST) => {
                    let (elem_ty, len) = self.read_list_header()?;
                    if elem_ty != CT_STRUCT {
                        return Err(BlobError::InvalidFormat(
                            "FileMetaData.key_value_metadata element type must be STRUCT".into(),
                        ));
                    }
                    key_value_metadata = Vec::with_capacity(len);
                    for _ in 0..len {
                        key_value_metadata.push(self.read_key_value()?);
                    }
                }
                (6, CT_BINARY) => created_by = Some(self.read_string()?),
                _ => self.skip_field(fty, 0)?,
            }
        }

        Ok(FileMetaData {
            version: version
                .ok_or_else(|| BlobError::InvalidFormat("FileMetaData missing version".into()))?,
            schema,
            num_rows: num_rows
                .ok_or_else(|| BlobError::InvalidFormat("FileMetaData missing num_rows".into()))?,
            row_groups,
            key_value_metadata,
            created_by,
        })
    }
}
