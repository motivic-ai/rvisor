//! Unit tests for `rvisor_blob::segment`.

use std::collections::BTreeMap;

use rvisor_protocol::{BlobClass, BlobId};

use crate::error::BlobError;
use crate::hash::hash_data;
use crate::segment::encoding::{
    CompressionCodec, IntEncoding, compress_page, decode_delta_binary_packed_i64,
    decode_plain_bool, decode_plain_byte_array, decode_plain_f64, decode_plain_i64,
    decompress_page, encode_delta_binary_packed_i64, encode_plain_bool, encode_plain_byte_array,
    encode_plain_f64, encode_plain_i64,
};
use crate::segment::partition::{
    DEFAULT_PARTITION_MS, SegmentCatalog, dedup_usage_intervals, partition_bucket_start,
};
use crate::segment::reader::ParquetSegmentReader;
use crate::segment::schemas::{
    DatasetKind, MAX_TAG_KEY_BYTES, MAX_TAG_VALUE_BYTES, MAX_TAGS_PER_JOB, UsageIntervalRecord,
    decode_tags_json, encode_tags_json, validate_tags,
};
use crate::segment::thrift::{
    CODEC_LZ4_RAW, ColumnChunk, ColumnMetaData, CompactReader, CompactWriter, DataPageHeader,
    ENCODING_DELTA_BINARY_PACKED, ENCODING_RLE, FileMetaData, KeyValue, PAGE_TYPE_DATA_PAGE,
    PARQUET_TYPE_INT64, PageHeader, REPETITION_REQUIRED, RowGroup, SchemaElement, Statistics,
};
use crate::segment::writer::{
    ColumnSpec, ColumnValues, PARQUET_MAGIC, ParquetSegmentWriter, SegmentWriteOptions,
};
use crate::store::{BlobMeta, BlobStore};
use crate::tiered::MemoryStore;

#[test]
fn thrift_file_metadata_and_page_header_roundtrip() {
    let stats = Statistics {
        null_count: Some(0),
        distinct_count: Some(42),
        min_value: Some(10i64.to_le_bytes().to_vec()),
        max_value: Some(999i64.to_le_bytes().to_vec()),
    };
    let fmd = FileMetaData {
        version: 2,
        schema: vec![
            SchemaElement {
                physical_type: None,
                type_length: None,
                repetition_type: None,
                name: "schema".to_owned(),
                num_children: Some(1),
                converted_type: None,
            },
            SchemaElement {
                physical_type: Some(PARQUET_TYPE_INT64),
                type_length: None,
                repetition_type: Some(REPETITION_REQUIRED),
                name: "ts".to_owned(),
                num_children: None,
                converted_type: None,
            },
        ],
        num_rows: 100,
        row_groups: vec![RowGroup {
            columns: vec![ColumnChunk {
                file_path: None,
                file_offset: 4,
                meta_data: Some(ColumnMetaData {
                    physical_type: PARQUET_TYPE_INT64,
                    encodings: vec![ENCODING_DELTA_BINARY_PACKED],
                    path_in_schema: vec!["ts".to_owned()],
                    codec: CODEC_LZ4_RAW,
                    num_values: 100,
                    total_uncompressed_size: 256,
                    total_compressed_size: 128,
                    key_value_metadata: vec![KeyValue {
                        key: "k".to_owned(),
                        value: Some("v".to_owned()),
                    }],
                    data_page_offset: 4,
                    index_page_offset: None,
                    dictionary_page_offset: None,
                    statistics: Some(stats.clone()),
                }),
            }],
            total_byte_size: 256,
            num_rows: 100,
            file_offset: Some(4),
            total_compressed_size: Some(128),
            ordinal: Some(0),
        }],
        key_value_metadata: vec![KeyValue {
            key: "rvisor.dataset".to_owned(),
            value: Some("job_metrics".to_owned()),
        }],
        created_by: Some("rvisor-blob".to_owned()),
    };

    let mut w = CompactWriter::new();
    w.write_file_meta_data(&fmd);
    let encoded = w.into_vec();
    let mut r = CompactReader::new(&encoded);
    let decoded = r.read_file_meta_data().unwrap();
    assert_eq!(decoded, fmd);
    assert_eq!(r.remaining(), 0);

    let ph = PageHeader {
        page_type: PAGE_TYPE_DATA_PAGE,
        uncompressed_page_size: 400,
        compressed_page_size: 120,
        crc: Some(12345),
        data_page_header: Some(DataPageHeader {
            num_values: 100,
            encoding: ENCODING_DELTA_BINARY_PACKED,
            definition_level_encoding: ENCODING_RLE,
            repetition_level_encoding: ENCODING_RLE,
            statistics: Some(stats),
        }),
        data_page_header_v2: None,
    };
    let mut pw = CompactWriter::new();
    pw.write_page_header(&ph);
    let pbytes = pw.into_vec();
    let mut pr = CompactReader::new(&pbytes);
    assert_eq!(pr.read_page_header().unwrap(), ph);
    assert_eq!(pr.remaining(), 0);
}

#[test]
fn thrift_rejects_truncated_and_oversized_inputs() {
    let mut r = CompactReader::new(&[0x15, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    assert!(r.read_file_meta_data().is_err());

    // List header claiming 500 elements in a 4-byte buffer must fail bounds check.
    let bad_list = [0x29, 0xfc, 0xf4, 0x03];
    let mut r2 = CompactReader::new(&bad_list);
    assert!(r2.read_file_meta_data().is_err());
}

#[test]
fn delta_binary_packed_handles_edge_cases() {
    // Empty
    let enc0 = encode_delta_binary_packed_i64(&[]);
    assert_eq!(
        decode_delta_binary_packed_i64(&enc0, 0).unwrap(),
        Vec::<i64>::new()
    );

    // Single element
    let enc1 = encode_delta_binary_packed_i64(&[-42]);
    assert_eq!(decode_delta_binary_packed_i64(&enc1, 1).unwrap(), vec![-42]);

    // Constant values (zero bit width)
    let consts = vec![1_700_000_000_000i64; 300];
    let enc_c = encode_delta_binary_packed_i64(&consts);
    assert!(enc_c.len() < 64, "constant series should compress tightly");
    assert_eq!(
        decode_delta_binary_packed_i64(&enc_c, consts.len()).unwrap(),
        consts
    );

    // Negative, oscillating, multi-block, and full i64 range extremes
    let mut mixed = vec![i64::MIN, i64::MAX, 0, -1, 1, -1_000_000_000, 1_000_000_000];
    for i in 0..400i64 {
        let sign = if i % 3 == 0 { -1 } else { 1 };
        mixed.push(1_700_000_000_000 + sign * (i * 17 + (i % 7)));
    }
    let enc_m = encode_delta_binary_packed_i64(&mixed);
    assert_eq!(
        decode_delta_binary_packed_i64(&enc_m, mixed.len()).unwrap(),
        mixed
    );
}

#[test]
fn plain_encodings_and_lz4_roundtrip() {
    let ints = vec![-100, 0, 1, 999_999_999_999];
    assert_eq!(
        decode_plain_i64(&encode_plain_i64(&ints), ints.len()).unwrap(),
        ints
    );

    let floats = vec![-1.5, 0.0, 3.25, 1e12];
    assert_eq!(
        decode_plain_f64(&encode_plain_f64(&floats), floats.len()).unwrap(),
        floats
    );

    let bools = vec![true, false, true, true, false, false, true, false, true];
    assert_eq!(
        decode_plain_bool(&encode_plain_bool(&bools), bools.len()).unwrap(),
        bools
    );

    let bytes = vec![b"".to_vec(), b"alpha".to_vec(), b"beta-123".to_vec()];
    let enc_b = encode_plain_byte_array(&bytes).unwrap();
    assert_eq!(decode_plain_byte_array(&enc_b, bytes.len()).unwrap(), bytes);

    let raw = b"repeated-log-line-payload-".repeat(64);
    let comp = compress_page(CompressionCodec::Lz4Raw, &raw);
    assert!(comp.len() < raw.len());
    let dec = decompress_page(CompressionCodec::Lz4Raw, &comp, raw.len()).unwrap();
    assert_eq!(dec, raw);
}

#[test]
fn tag_validation_and_canonical_json_encoding() {
    let mut tags = BTreeMap::new();
    tags.insert("z_key".to_owned(), "val_z".to_owned());
    tags.insert("a_key".to_owned(), "val_a".to_owned());
    let json = encode_tags_json(&tags).unwrap();
    assert_eq!(json, r#"{"a_key":"val_a","z_key":"val_z"}"#);
    assert_eq!(decode_tags_json(&json).unwrap(), tags);

    // Too many tags
    let mut too_many = BTreeMap::new();
    for i in 0..=MAX_TAGS_PER_JOB {
        too_many.insert(format!("k{i}"), "v".to_owned());
    }
    assert!(matches!(
        validate_tags(&too_many),
        Err(BlobError::InvalidFormat(_))
    ));

    // Oversized key
    let mut big_key = BTreeMap::new();
    big_key.insert("k".repeat(MAX_TAG_KEY_BYTES + 1), "v".to_owned());
    assert!(matches!(
        validate_tags(&big_key),
        Err(BlobError::InvalidFormat(_))
    ));

    // Oversized value
    let mut big_val = BTreeMap::new();
    big_val.insert("k".to_owned(), "v".repeat(MAX_TAG_VALUE_BYTES + 1));
    assert!(matches!(
        validate_tags(&big_val),
        Err(BlobError::InvalidFormat(_))
    ));
}

#[test]
fn dedup_usage_intervals_and_partition_alignment() {
    assert_eq!(
        partition_bucket_start(DEFAULT_PARTITION_MS + 12_345, DEFAULT_PARTITION_MS),
        DEFAULT_PARTITION_MS
    );

    let rec = UsageIntervalRecord {
        project_id: 7,
        env: "prod".to_owned(),
        app_id: "api".to_owned(),
        release_id: "rel-1".to_owned(),
        job_id: "job-1".to_owned(),
        attempt: 1,
        start_unix_ms: 1000,
        end_unix_ms: 61_000,
        alloc_cpu_millis: 1000,
        alloc_mem_mib: 512,
        obs_cpu_usec: 250_000,
        obs_mem_mib_sec: 10_000,
        tags: BTreeMap::new(),
    };
    let deduped = dedup_usage_intervals(vec![rec.clone(), rec.clone()]);
    assert_eq!(deduped.len(), 1);
}

#[test]
fn writer_enforces_max_segment_bytes_and_writes_par1_magic() {
    let store = MemoryStore::new();
    let schema = vec![ColumnSpec::i64("v")];
    let opts = SegmentWriteOptions {
        row_group_rows: 16,
        int_encoding: IntEncoding::Plain,
        compression: CompressionCodec::Uncompressed,
        max_segment_bytes: 32,
    };
    let mut w = ParquetSegmentWriter::new(schema.clone(), opts).unwrap();
    w.append_batch(&[ColumnValues::Int64((0..32).collect())])
        .unwrap();
    assert!(matches!(
        w.write_to_blob_store(&store),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut w2 = ParquetSegmentWriter::new(schema, SegmentWriteOptions::default()).unwrap();
    w2.append_batch(&[ColumnValues::Int64(vec![1, 2, 3])])
        .unwrap();
    let bytes = w2.finish().unwrap();
    assert_eq!(&bytes[..4], &PARQUET_MAGIC);
    assert_eq!(&bytes[bytes.len() - 4..], &PARQUET_MAGIC);
}

#[test]
fn catalog_encode_decode_roundtrip_and_invalid_version() {
    let cat = SegmentCatalog::new();
    let bytes = cat.encode().unwrap();
    let decoded = SegmentCatalog::decode(&bytes).unwrap();
    assert_eq!(decoded, cat);

    let mut bad_ver = bytes.clone();
    bad_ver[4] = 99;
    bad_ver[5] = 0;
    assert!(matches!(
        SegmentCatalog::decode(&bad_ver),
        Err(BlobError::UnsupportedVersion { .. })
    ));
}

fn push_test_uleb128(out: &mut Vec<u8>, mut value: u64) {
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

#[test]
fn delta_binary_packed_rejects_oversized_header_bounds() {
    // Oversized block_size (1 GiB worth of values per block) must be rejected without allocating.
    let mut bad_block = Vec::new();
    push_test_uleb128(&mut bad_block, 1 << 30);
    push_test_uleb128(&mut bad_block, 4);
    push_test_uleb128(&mut bad_block, 1);
    push_test_uleb128(&mut bad_block, 0);
    assert!(matches!(
        decode_delta_binary_packed_i64(&bad_block, 1),
        Err(BlobError::InvalidFormat(_))
    ));

    // Oversized miniblocks_per_block must be rejected without allocating.
    let mut bad_miniblocks = Vec::new();
    push_test_uleb128(&mut bad_miniblocks, 128);
    push_test_uleb128(&mut bad_miniblocks, 2048);
    push_test_uleb128(&mut bad_miniblocks, 1);
    push_test_uleb128(&mut bad_miniblocks, 0);
    assert!(matches!(
        decode_delta_binary_packed_i64(&bad_miniblocks, 1),
        Err(BlobError::InvalidFormat(_))
    ));

    // Oversized expected_values must be rejected before reading.
    assert!(matches!(
        decode_delta_binary_packed_i64(&[], 5 * 1024 * 1024),
        Err(BlobError::InvalidFormat(_))
    ));
}

#[test]
fn parquet_reader_rejects_short_tail_range_read() {
    struct ShortTailStore;

    impl BlobStore for ShortTailStore {
        fn put(&self, _id: &BlobId, _data: &[u8]) -> Result<BlobMeta, BlobError> {
            unreachable!()
        }

        fn get(&self, _id: &BlobId) -> Result<Vec<u8>, BlobError> {
            unreachable!()
        }

        fn get_range(&self, _id: &BlobId, _offset: u64, _len: usize) -> Result<Vec<u8>, BlobError> {
            // Return only 8 bytes (valid footer length + PAR1 magic) when 256 bytes were requested.
            let mut short = Vec::with_capacity(8);
            short.extend_from_slice(&100u32.to_le_bytes());
            short.extend_from_slice(&PARQUET_MAGIC);
            Ok(short)
        }

        fn head(&self, _id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            unreachable!()
        }

        fn delete(&self, _id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
            unreachable!()
        }

        fn list(&self, _class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            unreachable!()
        }
    }

    let id = hash_data(b"short-tail");
    assert!(matches!(
        ParquetSegmentReader::open(&ShortTailStore, id, 256),
        Err(BlobError::BufferTooShort {
            expected: 256,
            actual: 8
        })
    ));
}

#[test]
fn catalog_entries_in_range_handles_inverted_window_and_min_timestamp() {
    let cat = SegmentCatalog::new();
    let entries = cat.entries_in_range(
        1,
        DatasetKind::ExitedJobs,
        Some(DEFAULT_PARTITION_MS * 2 + 100),
        Some(DEFAULT_PARTITION_MS - 100),
    );
    assert!(entries.is_empty());

    assert_eq!(
        partition_bucket_start(i64::MIN, DEFAULT_PARTITION_MS),
        i64::MIN
    );
}
