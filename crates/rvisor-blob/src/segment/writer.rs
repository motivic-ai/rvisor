//! Standard Apache Parquet (`PAR1`) segment writer.
//!
//! Writes `PAR1` header, one or more row groups (each column chunk stored as a
//! standard Parquet v1 `DataPage` with per-column `Statistics`), Thrift Compact
//! `FileMetaData` footer, 4-byte little-endian footer length, and `PAR1` trailer.

use rvisor_protocol::BlobId;

use crate::DEFAULT_BLOB_CAP;
use crate::error::BlobError;
use crate::segment::encoding::{
    ColumnType, CompressionCodec, IntEncoding, compress_page, encode_delta_binary_packed_i64,
    encode_plain_bool, encode_plain_byte_array, encode_plain_f64, encode_plain_i64,
};
use crate::segment::thrift::{
    CONVERTED_TYPE_UTF8, ColumnChunk, ColumnMetaData, CompactWriter, DataPageHeader,
    ENCODING_PLAIN, ENCODING_RLE, FileMetaData, KeyValue, PAGE_TYPE_DATA_PAGE, PageHeader,
    REPETITION_REQUIRED, RowGroup, SchemaElement, Statistics,
};
use crate::store::BlobStore;

/// Standard Apache Parquet 4-byte header and trailer magic (`"PAR1"`).
pub const PARQUET_MAGIC: [u8; 4] = *b"PAR1";

/// Default number of rows per Parquet row group.
pub const DEFAULT_ROW_GROUP_ROWS: usize = 4_096;

/// Default maximum encoded byte size of a single Parquet segment blob (8 MiB).
pub const DEFAULT_MAX_SEGMENT_BYTES: usize = DEFAULT_BLOB_CAP;

/// Schema description for a single required leaf column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub column_type: ColumnType,
    /// When `true` on a `ByteArray` column, marks `ConvertedType::UTF8` in the Parquet schema.
    pub is_utf8: bool,
}

impl ColumnSpec {
    pub fn i64(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            column_type: ColumnType::Int64,
            is_utf8: false,
        }
    }

    pub fn f64(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            column_type: ColumnType::Double,
            is_utf8: false,
        }
    }

    pub fn bool(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            column_type: ColumnType::Boolean,
            is_utf8: false,
        }
    }

    pub fn utf8(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            column_type: ColumnType::ByteArray,
            is_utf8: true,
        }
    }

    pub fn bytes(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            column_type: ColumnType::ByteArray,
            is_utf8: false,
        }
    }
}

/// Typed column buffer used by [`ParquetSegmentWriter`] and [`ParquetSegmentReader`](super::reader::ParquetSegmentReader).
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnValues {
    Int64(Vec<i64>),
    Double(Vec<f64>),
    Boolean(Vec<bool>),
    ByteArray(Vec<Vec<u8>>),
}

impl ColumnValues {
    pub fn len(&self) -> usize {
        match self {
            Self::Int64(v) => v.len(),
            Self::Double(v) => v.len(),
            Self::Boolean(v) => v.len(),
            Self::ByteArray(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn column_type(&self) -> ColumnType {
        match self {
            Self::Int64(_) => ColumnType::Int64,
            Self::Double(_) => ColumnType::Double,
            Self::Boolean(_) => ColumnType::Boolean,
            Self::ByteArray(_) => ColumnType::ByteArray,
        }
    }
}

/// Configuration options for [`ParquetSegmentWriter`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SegmentWriteOptions {
    /// Maximum rows per Parquet row group.
    pub row_group_rows: usize,
    /// Encoding for `Int64` columns.
    pub int_encoding: IntEncoding,
    /// Compression codec for Parquet data pages.
    pub compression: CompressionCodec,
    /// Maximum encoded byte size allowed when writing a segment to a [`BlobStore`].
    pub max_segment_bytes: usize,
}

impl Default for SegmentWriteOptions {
    fn default() -> Self {
        Self {
            row_group_rows: DEFAULT_ROW_GROUP_ROWS,
            int_encoding: IntEncoding::DeltaBinaryPacked,
            compression: CompressionCodec::Lz4Raw,
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
        }
    }
}

/// Summary returned after writing a Parquet segment to a [`BlobStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentBlobSummary {
    pub blob_id: BlobId,
    pub byte_len: u64,
    pub row_count: u64,
    pub row_groups: usize,
}

/// Streaming writer producing standard Apache Parquet (`PAR1`) segment blobs.
pub struct ParquetSegmentWriter {
    schema: Vec<ColumnSpec>,
    options: SegmentWriteOptions,
    key_value_metadata: Vec<KeyValue>,
    buf: Vec<u8>,
    row_groups: Vec<RowGroup>,
    total_rows: u64,
}

impl ParquetSegmentWriter {
    /// Create a new writer for `schema` with `options`.
    pub fn new(schema: Vec<ColumnSpec>, options: SegmentWriteOptions) -> Result<Self, BlobError> {
        if schema.is_empty() {
            return Err(BlobError::InvalidFormat(
                "parquet schema must contain at least one column".into(),
            ));
        }
        if options.row_group_rows == 0 {
            return Err(BlobError::InvalidConfig(
                "row_group_rows must be greater than zero".into(),
            ));
        }
        if options.max_segment_bytes == 0 {
            return Err(BlobError::InvalidConfig(
                "max_segment_bytes must be greater than zero".into(),
            ));
        }
        let mut buf = Vec::with_capacity(4096);
        buf.extend_from_slice(&PARQUET_MAGIC);
        Ok(Self {
            schema,
            options,
            key_value_metadata: Vec::new(),
            buf,
            row_groups: Vec::new(),
            total_rows: 0,
        })
    }

    /// Attach file-level `KeyValue` metadata entries to the Parquet footer.
    pub fn with_key_value_metadata(mut self, kv: Vec<KeyValue>) -> Self {
        self.key_value_metadata = kv;
        self
    }

    /// Append a columnar batch, automatically splitting into row groups of
    /// `options.row_group_rows` rows.
    pub fn append_batch(&mut self, columns: &[ColumnValues]) -> Result<(), BlobError> {
        if columns.len() != self.schema.len() {
            return Err(BlobError::InvalidFormat(format!(
                "batch column count {} does not match schema column count {}",
                columns.len(),
                self.schema.len()
            )));
        }
        let batch_rows = columns[0].len();
        for (i, (spec, col)) in self.schema.iter().zip(columns.iter()).enumerate() {
            if col.column_type() != spec.column_type {
                return Err(BlobError::InvalidFormat(format!(
                    "column {i} ({}) type mismatch: expected {:?}, got {:?}",
                    spec.name,
                    spec.column_type,
                    col.column_type()
                )));
            }
            if col.len() != batch_rows {
                return Err(BlobError::InvalidFormat(format!(
                    "column {i} ({}) row count {} does not match batch row count {batch_rows}",
                    spec.name,
                    col.len()
                )));
            }
        }
        if batch_rows == 0 {
            return Ok(());
        }

        let mut start = 0usize;
        while start < batch_rows {
            let end = (start + self.options.row_group_rows).min(batch_rows);
            self.write_row_group(columns, start, end)?;
            start = end;
        }
        Ok(())
    }

    fn write_row_group(
        &mut self,
        columns: &[ColumnValues],
        start: usize,
        end: usize,
    ) -> Result<(), BlobError> {
        let rg_rows = end - start;
        let rg_rows_i32 = i32::try_from(rg_rows)
            .map_err(|_| BlobError::InvalidFormat("row group row count exceeds i32".into()))?;
        let rg_file_offset = i64::try_from(self.buf.len())
            .map_err(|_| BlobError::InvalidFormat("parquet file offset overflow".into()))?;
        let ordinal = i16::try_from(self.row_groups.len()).ok();

        let mut rg_columns = Vec::with_capacity(self.schema.len());
        let mut rg_uncompressed_bytes = 0i64;
        let mut rg_compressed_bytes = 0i64;

        for (spec, col) in self.schema.iter().zip(columns.iter()) {
            let (raw_values, encoding, stats) =
                encode_column_slice(col, start, end, self.options.int_encoding)?;
            let compressed_values = compress_page(self.options.compression, &raw_values);

            let uncompressed_page_size = i32::try_from(raw_values.len())
                .map_err(|_| BlobError::InvalidFormat("parquet page exceeds i32".into()))?;
            let compressed_page_size = i32::try_from(compressed_values.len()).map_err(|_| {
                BlobError::InvalidFormat("compressed parquet page exceeds i32".into())
            })?;

            let page_header = PageHeader {
                page_type: PAGE_TYPE_DATA_PAGE,
                uncompressed_page_size,
                compressed_page_size,
                crc: None,
                data_page_header: Some(DataPageHeader {
                    num_values: rg_rows_i32,
                    encoding,
                    definition_level_encoding: ENCODING_RLE,
                    repetition_level_encoding: ENCODING_RLE,
                    statistics: Some(stats.clone()),
                }),
                data_page_header_v2: None,
            };

            let mut hdr_writer = CompactWriter::new();
            hdr_writer.write_page_header(&page_header);
            let hdr_bytes = hdr_writer.into_vec();

            let data_page_offset = i64::try_from(self.buf.len())
                .map_err(|_| BlobError::InvalidFormat("parquet file offset overflow".into()))?;
            self.buf.extend_from_slice(&hdr_bytes);
            self.buf.extend_from_slice(&compressed_values);

            let total_uncompressed_size = (hdr_bytes.len() + raw_values.len()) as i64;
            let total_compressed_size = (hdr_bytes.len() + compressed_values.len()) as i64;
            rg_uncompressed_bytes += total_uncompressed_size;
            rg_compressed_bytes += total_compressed_size;

            rg_columns.push(ColumnChunk {
                file_path: None,
                file_offset: data_page_offset,
                meta_data: Some(ColumnMetaData {
                    physical_type: spec.column_type.parquet_type(),
                    encodings: vec![encoding],
                    path_in_schema: vec![spec.name.clone()],
                    codec: self.options.compression.parquet_codec(),
                    num_values: rg_rows as i64,
                    total_uncompressed_size,
                    total_compressed_size,
                    key_value_metadata: Vec::new(),
                    data_page_offset,
                    index_page_offset: None,
                    dictionary_page_offset: None,
                    statistics: Some(stats),
                }),
            });
        }

        self.row_groups.push(RowGroup {
            columns: rg_columns,
            total_byte_size: rg_uncompressed_bytes,
            num_rows: rg_rows as i64,
            file_offset: Some(rg_file_offset),
            total_compressed_size: Some(rg_compressed_bytes),
            ordinal,
        });
        self.total_rows = self.total_rows.saturating_add(rg_rows as u64);
        Ok(())
    }

    /// Finalize and return the complete standard Apache Parquet (`PAR1`) bytes.
    pub fn finish(mut self) -> Result<Vec<u8>, BlobError> {
        let mut thrift_schema = Vec::with_capacity(self.schema.len() + 1);
        thrift_schema.push(SchemaElement {
            physical_type: None,
            type_length: None,
            repetition_type: None,
            name: "schema".to_owned(),
            num_children: Some(self.schema.len() as i32),
            converted_type: None,
        });
        for spec in &self.schema {
            thrift_schema.push(SchemaElement {
                physical_type: Some(spec.column_type.parquet_type()),
                type_length: None,
                repetition_type: Some(REPETITION_REQUIRED),
                name: spec.name.clone(),
                num_children: None,
                converted_type: (spec.column_type == ColumnType::ByteArray && spec.is_utf8)
                    .then_some(CONVERTED_TYPE_UTF8),
            });
        }

        let fmd = FileMetaData {
            version: 2,
            schema: thrift_schema,
            num_rows: self.total_rows as i64,
            row_groups: self.row_groups,
            key_value_metadata: self.key_value_metadata,
            created_by: Some("rvisor-blob".to_owned()),
        };

        let mut footer_writer = CompactWriter::new();
        footer_writer.write_file_meta_data(&fmd);
        let footer_bytes = footer_writer.into_vec();
        let footer_len = u32::try_from(footer_bytes.len())
            .map_err(|_| BlobError::InvalidFormat("parquet footer exceeds u32".into()))?;

        self.buf.extend_from_slice(&footer_bytes);
        self.buf.extend_from_slice(&footer_len.to_le_bytes());
        self.buf.extend_from_slice(&PARQUET_MAGIC);
        Ok(self.buf)
    }

    /// Finalize the Parquet segment and store it in `store` as a `BlobClass::Data` blob.
    pub fn write_to_blob_store(
        self,
        store: &dyn BlobStore,
    ) -> Result<(BlobId, SegmentBlobSummary), BlobError> {
        let row_count = self.total_rows;
        let row_groups = self.row_groups.len();
        let max_bytes = self.options.max_segment_bytes;
        let bytes = self.finish()?;
        if bytes.len() > max_bytes {
            return Err(BlobError::InvalidFormat(format!(
                "parquet segment size {} exceeds max_segment_bytes {max_bytes}",
                bytes.len()
            )));
        }
        let byte_len = bytes.len() as u64;
        let (blob_id, _meta) = store.put_data(&bytes)?;
        let summary = SegmentBlobSummary {
            blob_id,
            byte_len,
            row_count,
            row_groups,
        };
        Ok((blob_id, summary))
    }
}

fn encode_column_slice(
    col: &ColumnValues,
    start: usize,
    end: usize,
    int_encoding: IntEncoding,
) -> Result<(Vec<u8>, i32, Statistics), BlobError> {
    match col {
        ColumnValues::Int64(vals) => {
            let slice = &vals[start..end];
            let (mut min_v, mut max_v) = (i64::MAX, i64::MIN);
            for &v in slice {
                if v < min_v {
                    min_v = v;
                }
                if v > max_v {
                    max_v = v;
                }
            }
            let raw = match int_encoding {
                IntEncoding::Plain => encode_plain_i64(slice),
                IntEncoding::DeltaBinaryPacked => encode_delta_binary_packed_i64(slice),
            };
            let stats = Statistics {
                null_count: Some(0),
                distinct_count: None,
                min_value: Some(min_v.to_le_bytes().to_vec()),
                max_value: Some(max_v.to_le_bytes().to_vec()),
            };
            Ok((raw, int_encoding.parquet_encoding(), stats))
        }
        ColumnValues::Double(vals) => {
            let slice = &vals[start..end];
            let mut min_v: Option<f64> = None;
            let mut max_v: Option<f64> = None;
            for &v in slice {
                if v.is_nan() {
                    continue;
                }
                min_v = Some(min_v.map_or(v, |m| m.min(v)));
                max_v = Some(max_v.map_or(v, |m| m.max(v)));
            }
            let raw = encode_plain_f64(slice);
            let stats = Statistics {
                null_count: Some(0),
                distinct_count: None,
                min_value: min_v.map(|v| v.to_le_bytes().to_vec()),
                max_value: max_v.map(|v| v.to_le_bytes().to_vec()),
            };
            Ok((raw, ENCODING_PLAIN, stats))
        }
        ColumnValues::Boolean(vals) => {
            let slice = &vals[start..end];
            let mut any_false = false;
            let mut any_true = false;
            for &v in slice {
                if v {
                    any_true = true;
                } else {
                    any_false = true;
                }
            }
            let min_b = u8::from(!any_false);
            let max_b = u8::from(any_true);
            let raw = encode_plain_bool(slice);
            let stats = Statistics {
                null_count: Some(0),
                distinct_count: None,
                min_value: Some(vec![min_b]),
                max_value: Some(vec![max_b]),
            };
            Ok((raw, ENCODING_PLAIN, stats))
        }
        ColumnValues::ByteArray(vals) => {
            let slice = &vals[start..end];
            let mut min_v: Option<&[u8]> = None;
            let mut max_v: Option<&[u8]> = None;
            for v in slice {
                let b = v.as_slice();
                min_v = Some(min_v.map_or(b, |m| if b < m { b } else { m }));
                max_v = Some(max_v.map_or(b, |m| if b > m { b } else { m }));
            }
            let raw = encode_plain_byte_array(slice)?;
            let stats = Statistics {
                null_count: Some(0),
                distinct_count: None,
                min_value: min_v.map(|b| b.to_vec()),
                max_value: max_v.map(|b| b.to_vec()),
            };
            Ok((raw, ENCODING_PLAIN, stats))
        }
    }
}
