#![forbid(unsafe_code)]

//! Content-addressed blob IDs, leaf-digest hashing, per-leaf framed compression,
//! index-blob envelopes, split rules, and store backends.
//!
//! Re-exports the wire [`BlobId`], [`BlobTag`], [`BlobClass`], [`HashAlgorithm`],
//! and [`Digest`] types from `rvisor-protocol`.

pub mod bucket_mount;
pub mod envelope;
pub mod error;
pub mod external;
pub mod frame;
pub mod hash;
pub mod key;
#[cfg(any(test, feature = "mock-s3"))]
pub mod mock_s3;
pub mod replication;
pub mod s3;
pub mod segment;
pub mod sigv4;
pub mod snapshot;
pub mod split;
pub mod store;
pub mod tiered;
pub mod tls;
pub mod vivid_snapshot;

pub use rvisor_protocol::{BlobClass, BlobId, BlobTag, Digest, HashAlgorithm};

pub use bucket_mount::{
    BucketProvider, BucketUri, DEFAULT_MULTIPART_PART_SIZE, DEFAULT_MULTIPART_THRESHOLD,
    ExternalListEntry, ExternalListPage, MAX_MULTIPART_PARTS, MIN_MULTIPART_PART_SIZE,
    MultipartUploadConfig,
};
pub use envelope::{
    BucketMountSpec, COLD_BOOT_SPEC_VERSION, ColdBootOptions, ColdBootSpec, ENVELOPE_HEADER_LEN,
    IndexEnvelope, IndexKind, MAX_SPEC_BUCKET_ENDPOINT_BYTES, MAX_SPEC_BUCKET_MOUNTS,
    MAX_SPEC_BUCKET_REGION_BYTES, MAX_SPEC_BUCKET_URI_BYTES, MAX_SPEC_NET_POLICY_BYTES,
    MAX_SPEC_PATH_BYTES, MAX_SPEC_SECRET_HOST_BYTES, MAX_SPEC_SECRET_HOSTS,
    MAX_SPEC_SECRET_NAME_BYTES, MAX_SPEC_SECRET_REFS, MAX_SPEC_USER_BYTES, MAX_SPEC_VOLUME_MOUNTS,
    SecretRefSpec, VolumeMountSpec,
};
pub use error::BlobError;
pub use external::{
    BucketMountGrant, ExternalCacheKey, ExternalObjectMeta, ExternalObjectRef, ExternalPin,
    ExternalRangeStore, normalize_and_validate_prefix, validate_key_within_prefix,
    validate_prefix_within_grant,
};
pub use frame::{
    Codec, FRAME_ENTRY_LEN, FRAME_FLAG_RAW, FRAMED_MAGIC, FRAMED_PREFIX_LEN, FRAMED_VERSION,
    FrameEntry, FramedBlob, FramedHeader, decode_framed_all, decode_framed_header,
    decode_framed_leaf, encode_framed,
};
pub use hash::{
    LEAF_MANIFEST_HEADER_LEN, LEAF_MANIFEST_MAGIC, LEAF_MANIFEST_VERSION, LeafManifest,
    ROOT_DOMAIN_PREFIX, hash_blob, hash_blob_with_leaf_size, hash_data, hash_index,
};
pub use key::{
    format_blob_id_hex, format_key, hex_decode_32, hex_encode, parse_blob_id_hex, parse_key,
};
#[cfg(any(test, feature = "mock-s3"))]
pub use mock_s3::MockS3Server;
pub use replication::{
    EvacuationConfig, EvacuationPassReport, EvacuationReport, ReplicatedRegionStore,
    ReplicationConfig, ReplicationFlushReport, ReplicationStats, ReplicationTopology,
    evacuate_region_blobs_once, evacuate_region_until_converged,
};
pub use s3::{
    DEFAULT_VERSIONED_GC_LIFECYCLE_RULE_ID, DELETE_OBJECTS_MAX, HeadObjectResponse, HttpRequest,
    HttpResponse, HttpTransport, ListPageStats, ObjectVersion, PlainHttpTransport, S3Api, S3Config,
    S3RequestCounter, S3RequestCounts, S3Store, VersionedGcLifecycleConfig,
    build_versioned_gc_lifecycle_xml,
};
pub use segment::{
    AppUsageHourlyReport, ColumnPredicate, ColumnSpec, ColumnType, ColumnValues, CompressionCodec,
    DEFAULT_MAX_SEGMENT_BYTES, DEFAULT_PARTITION_MS, DEFAULT_ROW_GROUP_ROWS, DatasetKind,
    ExitedJobRecord, HourlyUsageBucket, IntEncoding, JobTagSearchPage, LogChunkRecord,
    MAX_TAG_KEY_BYTES, MAX_TAG_VALUE_BYTES, MAX_TAGS_PER_JOB, MetricPointRecord, PARQUET_MAGIC,
    ParquetSegmentReader, ParquetSegmentWriter, ProjectId, QueryScope, ReadStats, RowGroupBatch,
    SEGMENT_CATALOG_MAGIC, SEGMENT_CATALOG_VERSION, SegmentBlobSummary, SegmentCatalog,
    SegmentEntry, SegmentPartitionKey, SegmentWriteOptions, TaggedJobSummary, UsageIntervalRecord,
    UsageTotals, dedup_usage_intervals, partition_bucket_start, query_app_usage_hourly,
    query_exited_job, query_job_logs, query_job_metrics, query_jobs_by_tags,
};
pub use sigv4::{
    ParsedAuthorization, S3Credentials, SigV4Request, SignedHeaders, hmac_sha256, sha256_hex,
    sign_request,
};
pub use snapshot::{
    CopyOutStats, EXTENT_INTERNAL_FANOUT, EXTENT_LEAF_SPAN, EXTENT_PAGE_SIZE, EXTENT_TREE_MAGIC,
    EXTENT_TREE_VERSION, ExtentDeltaWriter, ExtentRun, ExtentSource, ExtentTree, ExtentTreeNode,
    ExtentTreeWriter, ExtentWriteStats, FamilyArenaStore, FamilyId, FamilyOverlayStore,
    FamilyPurgeStats, SNAPSHOT_MANIFEST_MAGIC, SNAPSHOT_MANIFEST_VERSION, SnapshotKind,
    SnapshotManifest, SnapshotMode, SnapshotParts,
};
pub use split::{BlobSlice, CompactBlobSlice, ExtentPacker, PackedRuns, split_fixed};
pub use store::{BlobMeta, BlobStore, LocalDirStore};
pub use tiered::{MemoryStore, Tier, TieredStore};
pub use tls::{RustlsHttpTransport, decode_pem_certificates};

/// Default verification leaf size (64 KiB).
pub const DEFAULT_LEAF_SIZE: u32 = 64 * 1024;

/// Minimum supported verification leaf size (4 KiB).
pub const MIN_LEAF_SIZE: u32 = 4 * 1024;

/// Maximum supported verification leaf size (1 MiB).
pub const MAX_LEAF_SIZE: u32 = 1024 * 1024;

/// Default maximum blob size cap (8 MiB).
pub const DEFAULT_BLOB_CAP: usize = 8 * 1024 * 1024;

/// Default page-in batch: the most one guest fault reads and installs (256 KiB, a multiple of
/// [`DEFAULT_LEAF_SIZE`]).
pub const DEFAULT_FETCH_UNIT: usize = 256 * 1024;

/// Default cache fill unit: what a worker cache reads from upstream on a miss, counted from byte
/// zero of the blob. One blob at [`DEFAULT_BLOB_CAP`], so a blob packed at the default cap is one
/// upstream request and a shorter blob ends at its length.
pub const DEFAULT_FILL_UNIT: usize = DEFAULT_BLOB_CAP;

/// Binary magic bytes identifying an [`IndexEnvelope`] (`"RVIX"`).
pub const ENVELOPE_MAGIC: [u8; 4] = *b"RVIX";

/// Current [`IndexEnvelope`] binary format version.
pub const ENVELOPE_VERSION: u16 = 1;

/// Minimum supported [`IndexEnvelope`] binary format version.
pub const MIN_ENVELOPE_VERSION: u16 = 1;
