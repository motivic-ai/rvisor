#![forbid(unsafe_code)]

//! Per-machine blob cache daemon, private-copy uploader, working-set prefetch engine,
//! external bucket range cache, live-migration peer relay, and shared-volume call relay.

pub mod build_fetch;
pub mod cache;
pub mod client;
pub mod daemon;
pub mod error;
pub mod external;
pub mod job_disk;
pub mod lazy_disk;
pub mod mtls;
pub mod p2p;
pub mod peer;
pub mod presence;
pub mod profile;
pub mod proto;
pub mod ram_capture;
pub mod ram_restore;
pub mod relay;
pub mod store_adapter;
pub mod upload;
pub mod vivid_snapshot;
pub mod workingset;

pub use build_fetch::{
    BuildFetchPolicy, DEFAULT_MAX_WARDEN_BINARY_BYTES, VerifiedWardenBuild, WardenBuildFetcher,
    parse_build_version,
};
pub use cache::{
    CacheAccountingMode, CacheConfig, CacheStats, JOB_CHARGE_UNIT, LazyVerifyFailureHook,
    PagerBlobStore, PagerCache, PlainBlobStore, ResolvedBlobRange, VerifyMode, file_charge,
};
pub use client::{PAGER_CLIENT_SPIN_BUDGET, PagerClient, ResolvedRange, default_pager_ring_config};
pub use daemon::{PagerAdminClient, PagerConfig, PagerDaemon, run_pager_main};
pub use error::{ErrorCode, PagerError};
pub use external::{
    ExternalCache, ExternalCacheStats, ExternalFetcher, ExternalRangeStoreFetcher,
    ResolvedExternalRange, SandboxRegistration, external_object_hash,
};
pub use job_disk::{
    BaseDiskCache, DEFAULT_DISK_WINDOW_BYTES, DiskTreeWriteOptions, DiskTreeWriteStats, JobDisk,
    MaterializeStats, materialize, write_disk_tree,
};
pub use lazy_disk::{LazyDiskStats, LazyJobDisk, SPAN_CACHE_BLOBS};
#[cfg(unix)]
pub use mtls::SvidSighupReloader;
pub use mtls::{
    DEFAULT_SVID_RELOAD_INTERVAL, DEFAULT_SVID_RELOAD_INTERVAL_MS, DEFAULT_VOLUME_TLS_SERVER_NAME,
    PagerSvidPemMaterial, build_peer_stream_mtls_configs, build_volume_relay_client_tls,
    load_svid_from_pem_files, parse_server_name,
};
pub use p2p::{
    AzChunkTracker, AzTrackerClient, AzTrackerServer, AzTrackerServerConfig, ChunkBloomFilter,
    ChunkKey, ChunkPeerPlan, ChunkSeederClient, ChunkSeederConfig, ChunkSeederServer, ChunkSource,
    DEFAULT_HEDGE_TIMEOUT, DirectS3Directory, GossipBloomDirectory, GossipBloomMesh,
    MemoryChunkSource, P2pError, P2pMetrics, P2pMetricsSnapshot, P2pSeedingConfig, P2pSeedingStore,
    PagerCacheChunkSource, PeerDirectory, PeerEndpoint, TrackerStats, verify_blob_bytes,
    verify_chunk_sha256,
};
pub use peer::PeerRegistry;
pub use presence::{
    PRESENCE_CHECKSUM_LEN, PRESENCE_HEADER_LEN, PRESENCE_MAGIC, PRESENCE_VERSION, PresenceRecord,
    check_or_reset_boot_marker, format_blob_filename, parse_blob_filename, read_host_boot_id,
};
pub use profile::{
    BLOB_PROFILE_MAGIC, BLOB_PROFILE_VERSION, BlobProfile, BlobProfileKey, BlobProfileRecorder,
    HOT_SET_HINT_MAGIC, HOT_SET_HINT_VERSION, HotSetHintIndex, HotSetMapping, LogicalRange,
    LogicalSpace, ProfileTrigger,
};
pub use proto::{
    DEFAULT_PAGER_MAX_MSG_LEN, DEFAULT_PAGER_RING_CAPACITY, MIN_PAGER_PROTO_VERSION,
    PAGER_FRAME_HEADER_LEN, PAGER_PROTO_MAGIC, PAGER_PROTO_VERSION, PagerRequest, PagerResponse,
    PrefetchRange, RequestFrame, ResponseFrame, decode_request, decode_response, encode_request,
    encode_response, is_supported_proto_version, negotiate_version,
};
pub use ram_restore::{
    ApplyStats, BlobRangeSource, DEFAULT_RESOLVE_MAX_RETRY_DELAY, DEFAULT_RESOLVE_RETRY_DELAY,
    DEFAULT_RESOLVE_RETRY_TIMEOUT, FetchedImageRanges, RamPiece, RamRegion, RamRestoreCounters,
    RamRestorePlan, RamRestoreResolver, RamRestoreRetryPolicy, fetch_image_ranges,
};
pub use relay::{SocketVolumeRelayBackend, VolumeRelay, VolumeRelayBackend, VolumeRelayEndpoint};
pub use store_adapter::{
    DEFAULT_MAX_CACHED_FDS, PagerCacheBlobStore, PagerClientBlobStore, PagerStoreStats,
    PhysicalReadRange, ProfileRecordingBlobStore, RecordedProfileArtifacts,
};
pub use upload::{
    ClockFn, DEFAULT_FRESHNESS_WINDOW_F_MS, DEFAULT_MAX_EXISTENCE_ENTRIES, ExistenceCache,
    PagerUploader, UploadConfig, UploadStats, is_within_freshness_window, system_now_unix_ms,
};
pub use workingset::{
    PrefetchHandle, PrefetchPool, PrefetchReport, WORKING_SET_LIST_VERSION, WorkingSetList,
    WorkingSetRecorder, apply_working_set_prefetch,
};
