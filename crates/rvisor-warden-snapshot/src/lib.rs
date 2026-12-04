#![forbid(unsafe_code)]

//! Snapshot manifests, persistent copy-on-write extent trees, `BlobProfile`
//! working-set hints, schema upgrade registry, stop-the-world memory capture
//! with frozen extent holds and background commit, same-host in-memory fork,
//! lazy restore (`Resume` & `Clone`), and periodic/threshold pass scheduling
//! (`rvisor-warden-snapshot`, M3 Packages S1, S4, S5a, S5b, S9 & Issue #100).

pub mod capture;
pub mod cpu_compat;
pub mod error;
pub mod extent_tree;
pub mod handover;
pub mod manifest;
pub mod migration;
pub mod passes;
pub mod profile;
pub mod restore;
pub mod schema;
pub mod template_upgrade;

pub use capture::{
    BackgroundCommitHandle, CaptureInput, CaptureOptions, CleanPageRecord, CommittedSnapshot,
    FrozenExtentHold, FrozenSnapshot, ImageFileInodes, InMemoryForkResult, LazyBackedRange,
    SnapshotCommitStats, SnapshotEngine, SnapshotLineage, SnapshotTableSource, TableLineage,
    TableSource, TransientSecretsProvider, alloc_family_id,
};
pub use cpu_compat::{
    ARM64_CPU_FEATURES_WIRE_LEN, GUEST_CPU_TAG_ARM64, GUEST_CPU_TAG_X86_64, GuestCpuFeatures,
    X86_64_CPU_FEATURES_WIRE_LEN, validate_capture_pac_policy, validate_fp_ext_compat,
    validate_pac_capture_allowed, validate_restore_cpu_compat,
};
pub use error::SnapshotError;
pub use extent_tree::{
    DEFAULT_MAX_INTERNAL_CHILDREN, DEFAULT_MAX_LEAF_ENTRIES, EXTENT_TREE_MAGIC,
    EXTENT_TREE_VERSION, ExtentBacking, ExtentEntry, ExtentKey, ExtentTreeConfig, ExtentTreeNode,
    ExtentTreeReader, ExtentTreeWriteStats, ExtentTreeWriter, ExtentUpdate, InternalChild,
    MAX_TREE_DEPTH, OBJECT_NS_ADDRESS_SPACE, OBJECT_NS_FILE_CONTENT, OBJECT_NS_GPU_MEMORY,
    OBJECT_NS_SHARED_ANON, address_space_object_id, file_content_object_id, gpu_memory_object_id,
    is_shared_anon_object_id, shared_anon_object_id, shared_anon_raw_id,
};
pub use handover::{
    BlueHandoverCallbacks, BlueHandoverOutcome, CrashInjector, CrashPoint, ExtentPayloadDescriptor,
    ExternalFdDescriptor, ExternalFdKind, GreenHandoverCallbacks, GreenHandoverOutcome,
    HANDOVER_MAGIC, HANDOVER_PROTOCOL_VERSION, HandoverEnvelope, HandoverError, HandoverMessage,
    HandoverMetadata, HandoverPhase, HandoverStateMachine, HandoverTransport, InMemoryFd,
    InMemoryHandoverTransport, LoadedHandoverTable, MAX_EXTENT_DESCRIPTORS, MAX_EXTERNAL_FDS,
    MAX_HANDOVER_ENVELOPE_BYTES, MAX_HANDOVER_FDS, MAX_INLINE_PAYLOAD_BYTES, MAX_TABLE_DESCRIPTORS,
    PlacementEpochFence, TableImageDescriptor, load_handover_tables, run_blue_handover,
    run_green_handover,
};
pub use manifest::{
    CapturedTaskState, FileContentDesc, FsRootRef, GpuSnapshotMeta, MAX_TABLE_IMAGE_BYTES,
    MAX_TABLE_IMAGE_SLICES, MIN_SNAPSHOT_MANIFEST_VERSION, MemorySpaceDesc, RVIM_FS_KIND,
    SNAPSHOT_MANIFEST_MAGIC, SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotManifest,
    SnapshotMode, SnapshotParts, TABLE_IMAGE_INDEX_MAGIC, TABLE_IMAGE_INDEX_VERSION,
    TableImageIndex, TableImageRef, TablePersistMode, VmaSnapshotDesc, VolumeMountManifestEntry,
};
pub use migration::{
    CommitEpochGuard, DirtySource, GuestPageRange, InMemoryMigrationTransport,
    MAX_MIGRATION_FRAME_BYTES, MAX_MIGRATION_MANIFEST_BYTES, MAX_PEER_RANGES, MAX_PINNED_RANGES,
    MIGRATION_MANIFEST_MAGIC, MIGRATION_MANIFEST_VERSION, MIGRATION_WIRE_MAGIC,
    MIGRATION_WIRE_VERSION, MigrationCrashInjector, MigrationCrashPoint, MigrationError,
    MigrationFenceAuthority, MigrationLeaseFence, MigrationMessage, MigrationPhase,
    MigrationTransport, PeerRangeDescriptor, PeerRangePusher, PeerResidueTracker, PreCopyPolicy,
    PreCopyRoundStats, PreCopySession, PreCopyStats, PreCopyStopReason, ReleasedPeer,
    ResiduePullGuard, SourceMigrationCallbacks, SourceMigrationDriver, SourceMigrationOutcome,
    TargetMigrationCallbacks, TargetMigrationDriver, TargetMigrationOutcome,
    TransientMigrationManifest, canonicalize_guest_ranges,
};
pub use passes::{ExposureTracker, PassMetrics, PassPolicy, PassScheduler, PassTrigger};
pub use profile::{
    BLOB_PROFILE_MAGIC, BLOB_PROFILE_VERSION, BlobProfile, BlobProfileRecorder, CoalescedBlobRead,
    LogicalPageRange, ResolvedProfileRange,
};
pub use restore::{
    BackingStatsSnapshot, CloneContext, CloneResetHook, DEFAULT_PRELOAD_MAX_GAP_BYTES,
    DEFAULT_PRELOAD_MAX_READ_BYTES, HostResourceRebuilder, IdentityRewriteHook, PreloadReport,
    RebuildContext, RestoreInput, RestoreMode, RestoreOptions, RestoreResult,
    SnapshotExtentBacking, SnapshotTableTarget, TableTarget, WAN_PRELOAD_MAX_GAP_BYTES,
    WarmPageCache, WarmPageSlice,
};
pub use schema::{
    MigrationRowView, MultiHopSchemaStep, SchemaActivationPlan, SchemaActivationState,
    SchemaActivationTransition, SchemaHopSummary, SchemaMigrationAudit, SchemaPhase,
    SchemaRegistry, table_schema_digest,
};
pub use template_upgrade::{
    ManifestDigest, TemplateUpgradeOptions, TemplateUpgradeResult, upgrade_template_snapshot,
};
