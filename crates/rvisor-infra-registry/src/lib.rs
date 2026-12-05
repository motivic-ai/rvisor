#![forbid(unsafe_code)]

//! Live manifest registry, template schema-epoch upgrade mapping, and dedupe-safe blob
//! garbage collector.
//!
//! # Safety Guarantees & Dedupe-vs-GC Invariants
//! - **Envelope-only traversal:** GC marks reachable blobs strictly by reading
//!   [`IndexEnvelope::parse_refs`](rvisor_blob::IndexEnvelope::parse_refs) on
//!   `BlobClass::Index` blobs without ever parsing opaque payloads.
//! - **Fail-closed roots:** Live job roots and live volume roots (tree roots + unflushed log
//!   tail) are pulled at mark time; any provider error aborts the sweep and deletes zero blobs.
//! - **Grace-period invariant (versioned stores and freshly written blobs):**
//!   `grace_period_g_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
//!   - *Clock assumption:* Store write timestamps (`BlobMeta::last_written_unix_ms`) and the
//!     collector's [`Clock::now_unix_ms`] (captured as `mark_start_unix_ms` strictly BEFORE
//!     enumerating any roots or listing the store) may differ by at most `clock_slack_ms`
//!     (covering NTP skew and coarse filesystem `mtime` quantization).
//!   - *Stall assumption:* From the timestamp of a `put` or fresh existence check (at most `F`
//!     old) until the referencing root is durably visible to GC root queries, an uploader must
//!     not stall longer than `max_commit_time_ms`. If it stalls longer, it must revalidate
//!     (and re-put / re-reserve) before committing. Under this bound, any GC whose
//!     `mark_start_unix_ms` precedes root publication skips the blob as fresh, and any GC starting
//!     after root publication sees the root during mark.
//! - **Reservation invariant (unversioned stores):**
//!   - *What a reservation covers:* [`ManifestRegistry::reserve_blobs`] pins a set of `BlobId`s
//!     against deletion in both `MarkResult::marked` and
//!     [`ManifestRegistry::delete_if_unreserved_for_mark`]. It is a **pre-upload / pre-commit
//!     deletion pin**, not a committed root: the unversioned uploader protocol reserves a blob
//!     *before* calling `store.head` / `store.put`, so a reserved blob need not exist in the
//!     store yet. Mark transitively pins children of already-present reserved `Index` blobs,
//!     but only blobs reachable from *committed* roots are checked for `DanglingRef` /
//!     `MarkAborted`.
//!   - *From when to when:* Protection begins before `reserve_blobs` returns (mutually
//!     serialized against `delete_if_unreserved_for_mark` by per-blob stripe locks, so any
//!     concurrent delete either finishes before `reserve_blobs` returns — forcing the uploader's
//!     subsequent `head` to observe `None` and re-upload — or observes the reservation and
//!     skips deletion). Protection lasts until either:
//!     1. [`ManifestRegistry::release_reservation`] is called *after* the referencing root is
//!        published (atomically transferring protection into `released_protection` for every
//!        already-active `MarkLease` epoch, while any subsequent mark's `begin_mark` happens
//!        after root publication), or
//!     2. `now >= expires_unix_ms` (TTL expiry). Uploaders must never commit a root relying on
//!        a reservation whose remaining TTL does not strictly exceed `clock_slack_ms`; if an
//!        uploader stalls near expiry, it must re-reserve and re-check `store.head` first.

pub mod clock;
pub mod error;
pub mod family;
pub mod gc;
pub mod http;
pub mod mtls;
pub mod oci;
pub mod region;
pub mod registry;
pub mod roots;
pub mod staging;
pub mod state;
pub mod uploader;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::{DanglingReason, DanglingRef, RegistryError};
pub use family::{
    FAMILY_STATE_FILE_NAME, FAMILY_STATE_MAGIC, FAMILY_STATE_VERSION, FamilyCollector,
    FamilyGcReport, FamilyRecord, FamilyRegistry, LeasedProfileHint, MAX_LEASE_TTL_MS,
    ProfileHintKey, SnapshotLease,
};
pub use gc::{GarbageCollector, GcConfig, GcReport, MarkResult, verify_reachable_closure};
pub use http::{
    DEFAULT_MAX_CONNECTIONS, HttpRequest, HttpResponse, MAX_OCI_BODY_BYTES, MtlsHttpResponse,
    RegistryHttpHandler, RegistryHttpServer, RegistryHttpServerHandle, RegistryMtlsClient,
    authorize_request, send_mtls_http_request, wake_http_listener,
};
#[cfg(unix)]
pub use mtls::SvidSighupReloader;
pub use mtls::{
    DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, DEFAULT_LOG_TLS_SERVER_NAME,
    DEFAULT_REGISTRY_CLIENT_ROLES, DEFAULT_SVID_RELOAD_INTERVAL, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    DEFAULT_VOLUME_TLS_SERVER_NAME, RegistrySvidPemMaterial, build_data_client_tls,
    build_log_client_tls, build_registry_server_tls, build_volume_client_tls,
    load_svid_from_pem_files, parse_client_roles, parse_server_name,
};
pub use oci::{
    DEFAULT_MAX_OCI_BLOB_BYTES, DEFAULT_MAX_OCI_MANIFEST_BYTES, DEFAULT_OCI_SERVICE_NAME,
    IssuedBearerToken, OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE, OciAction, OciAuthError,
    OciBlobRecord, OciDiskCache, OciError, OciErrorCode, OciIngestOutcome, OciManifestRecord,
    OciPrincipal, OciRegistry, OciRegistryConfig, OciTokenAuthenticator, UploadManager,
    UploadSessionInfo, WorkspaceTokenAuthenticator, WorkspaceTokenGrant, format_sha256_digest,
    oci_named_image_name, parse_sha256_digest, validate_repo_name, validate_tag,
};
pub use region::{
    RegionHealthState, RegionReplicationController, RegionStateTransition, ReplicationStatus,
    SweepGate, SweepPauseGuard, SweepRunGuard,
};
pub use registry::{ManifestRegistry, MarkLease, open_unified_registries};
pub use roots::{
    CompositeLiveRootSource, CompositeVolumeRootSource, DataServiceLiveRootSource,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource, LogClientLiveRootSource,
    ShardLogLiveRootSource, VolumeRootSource, VolumeRoots, VolumeServiceRootSource,
    parse_volume_shard_endpoints,
};
pub use staging::{
    BlobCollector, CollectionSummary, CondemnOutcome, CondemnPhaseResult, LocalStagingTier,
    ResurrectOutcome, S3StagingTier, StagingBlobStore, StagingGarbageCollector, StagingGcConfig,
    StagingGcReport, StagingLookupStats, StagingMarkResult, StagingTier, StagingUploadOutcome,
    StoreStagingTier, UploaderCheckOutcome,
};
pub use state::{
    BuildEntry, ManifestMetadata, NamedImageEntry, NamedSnapshotEntry, RegistryState,
    ReservationEntry, ReservationId, STATE_FILE_NAME, STATE_MAGIC, STATE_VERSION, SnapshotEntry,
    TemplateEntry,
};
pub use uploader::{
    FreshnessExistenceCache, UploadOutcome, upload_data_with_dedupe, upload_index_with_dedupe,
    upload_with_dedupe,
};
