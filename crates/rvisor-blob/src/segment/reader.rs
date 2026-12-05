//! Ranged Apache Parquet (`PAR1`) segment reader over `&dyn BlobStore`.
//!
//! Reads only the trailing footer tail via [`BlobStore::get_range`], prunes
//! non-matching row groups using per-column `Statistics`, and fetches only the
//! requested projected column byte ranges.

use rvisor_protocol::BlobId;

use crate::error::BlobError;
use crate::segment::encoding::{
    ColumnType, CompressionCodec, IntEncoding, decode_delta_binary_packed_i64, decode_plain_bool,
    decode_plain_byte_array, decode_plain_f64, decode_plain_i64, decompress_page,
};
use crate::segment::thrift::{
    ColumnMetaData, CompactReader, ENCODING_PLAIN, FileMetaData, PAGE_TYPE_DATA_PAGE,
    PAGE_TYPE_DATA_PAGE_V2, RowGroup, Statistics,
};
use crate::segment::writer::{ColumnValues, PARQUET_MAGIC};
use crate::store::BlobStore;

/// Default trailing read window when opening a Parquet segment footer (16 KiB).
const INITIAL_TAIL_READ_BYTES: u64 = 16 * 1024;
/// Maximum permitted Parquet footer size (16 MiB).
const MAX_PARQUET_FOOTER_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum permitted uncompressed Parquet page size (64 MiB).
const MAX_UNCOMPRESSED_PAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum permitted row count in a single Parquet row group.
const MAX_ROW_GROUP_ROWS: usize = 4 * 1024 * 1024;

/// Exact I/O and pruning counters accumulated during ranged Parquet reads.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ReadStats {
    pub range_requests: u64,
    pub bytes_read: u64,
    pub row_groups_total: usize,
    pub row_groups_pruned: usize,
}

impl ReadStats {
    pub fn add(&mut self, other: &Self) {
        self.range_requests = self.range_requests.saturating_add(other.range_requests);
        self.bytes_read = self.bytes_read.saturating_add(other.bytes_read);
        self.row_groups_total = self.row_groups_total.saturating_add(other.row_groups_total);
        self.row_groups_pruned = self
            .row_groups_pruned
            .saturating_add(other.row_groups_pruned);
    }
}

/// Row-group pruning predicate evaluated against Parquet `ColumnMetaData.statistics`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ColumnPredicate {
    /// Keep row groups whose `[min, max]` overlaps `[min, max]` (inclusive).
    I64Range {
        column: String,
        min: Option<i64>,
        max: Option<i64>,
    },
    /// Keep row groups whose `[min, max]` contains `value`.
    I64Eq { column: String, value: i64 },
    /// Keep row groups whose byte `[min, max]` overlaps `[min, max]` (inclusive).
    BytesRange {
        column: String,
        min: Option<Vec<u8>>,
        max: Option<Vec<u8>>,
    },
    /// Keep row groups whose byte `[min, max]` contains `value`.
    BytesEq { column: String, value: Vec<u8> },
}

/// Decoded projected columns for a single surviving Parquet row group.
#[derive(Clone, Debug, PartialEq)]
pub struct RowGroupBatch {
    pub row_group_index: usize,
    pub num_rows: usize,
    pub columns: Vec<(String, ColumnValues)>,
}

impl RowGroupBatch {
    pub fn column(&self, name: &str) -> Result<&ColumnValues, BlobError> {
        self.columns
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
            .ok_or_else(|| BlobError::InvalidFormat(format!("missing projected column {name:?}")))
    }

    pub fn i64_col(&self, name: &str) -> Result<&[i64], BlobError> {
        match self.column(name)? {
            ColumnValues::Int64(v) => Ok(v),
            other => Err(BlobError::InvalidFormat(format!(
                "column {name:?} has type {:?}, expected Int64",
                other.column_type()
            ))),
        }
    }

    pub fn f64_col(&self, name: &str) -> Result<&[f64], BlobError> {
        match self.column(name)? {
            ColumnValues::Double(v) => Ok(v),
            other => Err(BlobError::InvalidFormat(format!(
                "column {name:?} has type {:?}, expected Double",
                other.column_type()
            ))),
        }
    }

    pub fn bool_col(&self, name: &str) -> Result<&[bool], BlobError> {
        match self.column(name)? {
            ColumnValues::Boolean(v) => Ok(v),
            other => Err(BlobError::InvalidFormat(format!(
                "column {name:?} has type {:?}, expected Boolean",
                other.column_type()
            ))),
        }
    }

    pub fn bytes_col(&self, name: &str) -> Result<&[Vec<u8>], BlobError> {
        match self.column(name)? {
            ColumnValues::ByteArray(v) => Ok(v),
            other => Err(BlobError::InvalidFormat(format!(
                "column {name:?} has type {:?}, expected ByteArray",
                other.column_type()
            ))),
        }
    }
}

/// Ranged reader over a Parquet segment blob stored in a [`BlobStore`].
pub struct ParquetSegmentReader {
    blob_id: BlobId,
    total_len: u64,
    metadata: FileMetaData,
    stats: ReadStats,
}

impl ParquetSegmentReader {
    /// Open a Parquet segment by reading only its trailing footer via [`BlobStore::get_range`].
    pub fn open(store: &dyn BlobStore, blob_id: BlobId, total_len: u64) -> Result<Self, BlobError> {
        if total_len < 12 {
            return Err(BlobError::BufferTooShort {
                expected: 12,
                actual: total_len as usize,
            });
        }

        let mut stats = ReadStats::default();
        let tail_len = total_len.min(INITIAL_TAIL_READ_BYTES) as usize;
        let tail_offset = total_len - tail_len as u64;
        let tail = store.get_range(&blob_id, tail_offset, tail_len)?;
        stats.range_requests += 1;
        stats.bytes_read += tail.len() as u64;

        if tail.len() != tail_len {
            return Err(BlobError::BufferTooShort {
                expected: tail_len,
                actual: tail.len(),
            });
        }

        let magic: [u8; 4] = tail[tail.len() - 4..].try_into().expect("4 bytes");
        if magic != PARQUET_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: PARQUET_MAGIC,
                actual: magic,
            });
        }

        let footer_len = u32::from_le_bytes(
            tail[tail.len() - 8..tail.len() - 4]
                .try_into()
                .expect("4 bytes"),
        ) as u64;

        if footer_len > MAX_PARQUET_FOOTER_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "parquet footer_len {footer_len} exceeds max {MAX_PARQUET_FOOTER_BYTES}"
            )));
        }

        // Footer cannot overlap the leading 4-byte PAR1 magic.
        if footer_len + 12 > total_len {
            return Err(BlobError::InvalidFormat(format!(
                "parquet footer_len {footer_len} exceeds file length {total_len}"
            )));
        }

        let footer_owned;
        let footer_slice: &[u8] = if footer_len + 8 <= tail.len() as u64 {
            let start = tail.len() - 8 - footer_len as usize;
            let end = tail.len() - 8;
            &tail[start..end]
        } else {
            // Only fetch the missing prefix ahead of `tail_offset` so already-fetched tail bytes
            // are never transferred twice.
            let footer_offset = total_len - 8 - footer_len;
            let missing_len = (tail_offset - footer_offset) as usize;
            let mut prefix = store.get_range(&blob_id, footer_offset, missing_len)?;
            stats.range_requests += 1;
            stats.bytes_read += prefix.len() as u64;
            if prefix.len() != missing_len {
                return Err(BlobError::BufferTooShort {
                    expected: missing_len,
                    actual: prefix.len(),
                });
            }
            prefix.extend_from_slice(&tail[..tail.len() - 8]);
            footer_owned = prefix;
            &footer_owned
        };

        let mut reader = CompactReader::new(footer_slice);
        let metadata = reader.read_file_meta_data()?;
        stats.row_groups_total = metadata.row_groups.len();

        Ok(Self {
            blob_id,
            total_len,
            metadata,
            stats,
        })
    }

    pub fn metadata(&self) -> &FileMetaData {
        &self.metadata
    }

    pub fn stats(&self) -> ReadStats {
        self.stats
    }

    /// Read only the requested `columns` from row groups that survive `predicates`.
    pub fn read_projected(
        &mut self,
        store: &dyn BlobStore,
        columns: &[&str],
        predicates: &[ColumnPredicate],
    ) -> Result<Vec<RowGroupBatch>, BlobError> {
        let leaf_names = self.leaf_column_names();
        let mut projected_indices = Vec::with_capacity(columns.len());
        for &col_name in columns {
            let idx = leaf_names
                .iter()
                .position(|n| n == col_name)
                .ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "column {col_name:?} not found in parquet schema"
                    ))
                })?;
            projected_indices.push((idx, col_name.to_owned()));
        }

        let mut batches = Vec::new();
        for rg_idx in 0..self.metadata.row_groups.len() {
            let rg = &self.metadata.row_groups[rg_idx];
            if !row_group_matches(rg, &leaf_names, predicates) {
                self.stats.row_groups_pruned += 1;
                continue;
            }
            let num_rows = usize::try_from(rg.num_rows).map_err(|_| {
                BlobError::InvalidFormat(format!("negative row group num_rows {}", rg.num_rows))
            })?;
            if num_rows > MAX_ROW_GROUP_ROWS {
                return Err(BlobError::InvalidFormat(format!(
                    "row group num_rows {num_rows} exceeds max {MAX_ROW_GROUP_ROWS}"
                )));
            }

            // Extract column chunk metadata needed before mutating self.stats.
            let mut fetches = Vec::with_capacity(projected_indices.len());
            for (col_idx, col_name) in &projected_indices {
                let chunk = rg.columns.get(*col_idx).ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "row group {rg_idx} missing column index {col_idx}"
                    ))
                })?;
                let meta = chunk.meta_data.as_ref().ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "row group {rg_idx} column {col_idx} missing ColumnMetaData"
                    ))
                })?;
                fetches.push((col_name.clone(), meta.clone()));
            }

            let mut decoded_cols = Vec::with_capacity(fetches.len());
            for (col_name, meta) in fetches {
                let values = self.read_column_chunk(store, &meta, num_rows)?;
                decoded_cols.push((col_name, values));
            }

            batches.push(RowGroupBatch {
                row_group_index: rg_idx,
                num_rows,
                columns: decoded_cols,
            });
        }

        Ok(batches)
    }

    fn leaf_column_names(&self) -> Vec<String> {
        self.metadata
            .schema
            .iter()
            .skip(1)
            .map(|e| e.name.clone())
            .collect()
    }

    fn read_column_chunk(
        &mut self,
        store: &dyn BlobStore,
        meta: &ColumnMetaData,
        expected_rows: usize,
    ) -> Result<ColumnValues, BlobError> {
        let offset = u64::try_from(meta.data_page_offset).map_err(|_| {
            BlobError::InvalidFormat(format!(
                "negative data_page_offset {}",
                meta.data_page_offset
            ))
        })?;
        let compressed_len = usize::try_from(meta.total_compressed_size).map_err(|_| {
            BlobError::InvalidFormat(format!(
                "invalid total_compressed_size {}",
                meta.total_compressed_size
            ))
        })?;
        if offset.saturating_add(compressed_len as u64) > self.total_len {
            return Err(BlobError::OutOfBounds {
                offset,
                len: compressed_len as u64,
                total: self.total_len,
            });
        }

        let chunk_bytes = store.get_range(&self.blob_id, offset, compressed_len)?;
        self.stats.range_requests += 1;
        self.stats.bytes_read += chunk_bytes.len() as u64;

        let codec = CompressionCodec::from_parquet_codec(meta.codec)?;
        let col_type = ColumnType::from_parquet_type(meta.physical_type)?;

        let mut reader = CompactReader::new(&chunk_bytes);
        let page_header = reader.read_page_header()?;
        let payload_start = reader.position();

        let comp_page_len = usize::try_from(page_header.compressed_page_size).map_err(|_| {
            BlobError::InvalidFormat("negative compressed_page_size in PageHeader".into())
        })?;
        let uncomp_page_len =
            usize::try_from(page_header.uncompressed_page_size).map_err(|_| {
                BlobError::InvalidFormat("negative uncompressed_page_size in PageHeader".into())
            })?;
        if uncomp_page_len > MAX_UNCOMPRESSED_PAGE_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "parquet uncompressed_page_size {uncomp_page_len} exceeds max {MAX_UNCOMPRESSED_PAGE_BYTES}"
            )));
        }

        let payload_end = payload_start
            .checked_add(comp_page_len)
            .ok_or_else(|| BlobError::InvalidFormat("page payload end overflow".into()))?;
        if payload_end > chunk_bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: payload_end,
                actual: chunk_bytes.len(),
            });
        }

        let (num_values, encoding, raw_values) = match page_header.page_type {
            PAGE_TYPE_DATA_PAGE => {
                let dph = page_header.data_page_header.ok_or_else(|| {
                    BlobError::InvalidFormat("DATA_PAGE missing data_page_header".into())
                })?;
                let num_values = usize::try_from(dph.num_values).map_err(|_| {
                    BlobError::InvalidFormat("negative num_values in DataPageHeader".into())
                })?;
                if num_values > MAX_ROW_GROUP_ROWS {
                    return Err(BlobError::InvalidFormat(format!(
                        "page num_values {num_values} exceeds max {MAX_ROW_GROUP_ROWS}"
                    )));
                }
                if num_values != expected_rows {
                    return Err(BlobError::LengthMismatch {
                        expected: expected_rows as u64,
                        actual: num_values as u64,
                    });
                }
                let raw = decompress_page(
                    codec,
                    &chunk_bytes[payload_start..payload_end],
                    uncomp_page_len,
                )?;
                (num_values, dph.encoding, raw)
            }
            PAGE_TYPE_DATA_PAGE_V2 => {
                let dph2 = page_header.data_page_header_v2.ok_or_else(|| {
                    BlobError::InvalidFormat("DATA_PAGE_V2 missing data_page_header_v2".into())
                })?;
                let num_values = usize::try_from(dph2.num_values).map_err(|_| {
                    BlobError::InvalidFormat("negative num_values in DataPageHeaderV2".into())
                })?;
                if num_values > MAX_ROW_GROUP_ROWS {
                    return Err(BlobError::InvalidFormat(format!(
                        "page num_values {num_values} exceeds max {MAX_ROW_GROUP_ROWS}"
                    )));
                }
                if num_values != expected_rows {
                    return Err(BlobError::LengthMismatch {
                        expected: expected_rows as u64,
                        actual: num_values as u64,
                    });
                }
                if dph2.definition_levels_byte_length < 0 || dph2.repetition_levels_byte_length < 0
                {
                    return Err(BlobError::InvalidFormat("negative v2 levels length".into()));
                }
                let levels_i32 = dph2
                    .definition_levels_byte_length
                    .checked_add(dph2.repetition_levels_byte_length)
                    .ok_or_else(|| BlobError::InvalidFormat("v2 levels length overflow".into()))?;
                let levels_len = usize::try_from(levels_i32)
                    .map_err(|_| BlobError::InvalidFormat("negative v2 levels length".into()))?;
                if levels_len > comp_page_len || levels_len > uncomp_page_len {
                    return Err(BlobError::InvalidFormat(
                        "v2 levels length exceeds page size".into(),
                    ));
                }
                let data_slice = &chunk_bytes[payload_start + levels_len..payload_end];
                let raw = if dph2.is_compressed {
                    decompress_page(codec, data_slice, uncomp_page_len - levels_len)?
                } else {
                    data_slice.to_vec()
                };
                (num_values, dph2.encoding, raw)
            }
            other => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "parquet.page_type",
                    value: other as u64,
                });
            }
        };

        match col_type {
            ColumnType::Int64 => {
                let enc = IntEncoding::from_parquet_encoding(encoding)?;
                let vals = match enc {
                    IntEncoding::Plain => decode_plain_i64(&raw_values, num_values)?,
                    IntEncoding::DeltaBinaryPacked => {
                        decode_delta_binary_packed_i64(&raw_values, num_values)?
                    }
                };
                Ok(ColumnValues::Int64(vals))
            }
            ColumnType::Double => {
                if encoding != ENCODING_PLAIN {
                    return Err(BlobError::InvalidDiscriminant {
                        field: "parquet.double_encoding",
                        value: encoding as u64,
                    });
                }
                Ok(ColumnValues::Double(decode_plain_f64(
                    &raw_values,
                    num_values,
                )?))
            }
            ColumnType::Boolean => {
                if encoding != ENCODING_PLAIN {
                    return Err(BlobError::InvalidDiscriminant {
                        field: "parquet.boolean_encoding",
                        value: encoding as u64,
                    });
                }
                Ok(ColumnValues::Boolean(decode_plain_bool(
                    &raw_values,
                    num_values,
                )?))
            }
            ColumnType::ByteArray => {
                if encoding != ENCODING_PLAIN {
                    return Err(BlobError::InvalidDiscriminant {
                        field: "parquet.byte_array_encoding",
                        value: encoding as u64,
                    });
                }
                Ok(ColumnValues::ByteArray(decode_plain_byte_array(
                    &raw_values,
                    num_values,
                )?))
            }
        }
    }
}

fn row_group_matches(rg: &RowGroup, leaf_names: &[String], predicates: &[ColumnPredicate]) -> bool {
    for pred in predicates {
        let col_name = match pred {
            ColumnPredicate::I64Range { column, .. }
            | ColumnPredicate::I64Eq { column, .. }
            | ColumnPredicate::BytesRange { column, .. }
            | ColumnPredicate::BytesEq { column, .. } => column.as_str(),
        };
        let Some(col_idx) = leaf_names.iter().position(|n| n == col_name) else {
            continue;
        };
        let Some(stats) = rg
            .columns
            .get(col_idx)
            .and_then(|c| c.meta_data.as_ref())
            .and_then(|m| m.statistics.as_ref())
        else {
            continue;
        };
        if !statistics_match(stats, pred) {
            return false;
        }
    }
    true
}

fn statistics_match(stats: &Statistics, pred: &ColumnPredicate) -> bool {
    match pred {
        ColumnPredicate::I64Range { min, max, .. } => {
            let (Some(s_min), Some(s_max)) =
                (stat_i64(&stats.min_value), stat_i64(&stats.max_value))
            else {
                return true;
            };
            if let Some(q_min) = min
                && s_max < *q_min
            {
                return false;
            }
            if let Some(q_max) = max
                && s_min > *q_max
            {
                return false;
            }
            true
        }
        ColumnPredicate::I64Eq { value, .. } => {
            let (Some(s_min), Some(s_max)) =
                (stat_i64(&stats.min_value), stat_i64(&stats.max_value))
            else {
                return true;
            };
            *value >= s_min && *value <= s_max
        }
        ColumnPredicate::BytesRange { min, max, .. } => {
            let (Some(s_min), Some(s_max)) = (&stats.min_value, &stats.max_value) else {
                return true;
            };
            if let Some(q_min) = min
                && s_max.as_slice() < q_min.as_slice()
            {
                return false;
            }
            if let Some(q_max) = max
                && s_min.as_slice() > q_max.as_slice()
            {
                return false;
            }
            true
        }
        ColumnPredicate::BytesEq { value, .. } => {
            let (Some(s_min), Some(s_max)) = (&stats.min_value, &stats.max_value) else {
                return true;
            };
            value.as_slice() >= s_min.as_slice() && value.as_slice() <= s_max.as_slice()
        }
    }
}

fn stat_i64(bytes: &Option<Vec<u8>>) -> Option<i64> {
    let b = bytes.as_ref()?;
    let arr: [u8; 8] = b.as_slice().try_into().ok()?;
    Some(i64::from_le_bytes(arr))
}
