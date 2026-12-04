#![forbid(unsafe_code)]

//! Image-local ID filesystem format (`RVIM`) and OCI / `docker save` image ingestor.
//!
//! Stored images live in `rvisor-blob` as an [`IndexEnvelope`](rvisor_blob::IndexEnvelope) of
//! kind [`IndexKind::ImageIndex`](rvisor_blob::IndexKind::ImageIndex) whose `refs` table lists
//! every content-addressed data blob backing file extents, and whose binary payload encodes
//! flat, fixed-layout inode/dirent/extent tables with image-local inode IDs (`1..=N`, root `1`).

pub mod build;
pub mod cache_mount;
pub mod context_upload;
pub mod corpus;
pub mod delta;
pub mod dockerfile;
mod erofs_writer;
pub mod error;
pub mod executor;
mod ext4_writer;
pub mod format;
pub mod gpu_layer;
pub mod ingest;
pub mod json;
pub mod mounts;
pub mod overlay;
pub mod reader;
pub mod receipt;
pub mod recipe;
pub mod registry;
pub mod spec;
pub mod vivid_disk;

pub use build::{
    BUILD_INDEX_HEADER_LEN, BUILD_INDEX_MAGIC, BUILD_INDEX_VERSION, BUILD_STEP_ENTRY_LEN,
    BuildContext, BuildIndex, BuildOptions, BuildPlan, BuildStagePlan, BuildStep, BuildStepKind,
    CopyFrom, CopySourceFs, MAX_PLAN_RETAINED_BYTES, MAX_STAGE_ARG_BYTES, MAX_STAGE_ARGS,
    MAX_STAGE_ENV_BYTES, MAX_STAGE_ENV_VARS, MAX_STAGE_WORKDIR_BYTES, MIN_BUILD_INDEX_VERSION,
    STEP_CACHE_KEY_DOMAIN, StepCacheKey, StepParent, compute_step_cache_key,
    compute_step_cache_key_with_bind_sources, ingest_build_context,
    ingest_build_context_with_ignore,
};
pub use cache_mount::{BuildCacheStore, CacheMountKey, CacheMountLease};
pub use context_upload::{
    CommitResult, ContextEntry, ContextEntryKind, ContextReceiver, ContextUploadError,
    ContextUploadOptions, CountingStore, MAX_CONTEXT_ENTRIES, MAX_MISSING_DIGESTS,
    MAX_PUT_FILE_BYTES, MAX_PUT_FILES_COUNT, MAX_PUT_FILES_TOTAL_BYTES, PutFilesResult,
    TarContextResult, commit as commit_context, data_blob_id, index_blob_id,
    ingest_tar as ingest_context_tar, listing as context_listing,
    missing as missing_context_digests, put_files as put_context_files,
};
pub use corpus::{
    CORPUS_MANIFEST_FORMAT, CORPUS_MTIME_EPOCH, CORPUS_SAMPLE_FILES, CORPUS_XATTR_NAME,
    CorpusContent, CorpusDigest, CorpusFile, CorpusKind, CorpusManifest, CorpusSpec, CorpusSymlink,
    DEFAULT_CORPUS_SEED,
};
pub use delta::{
    DeltaContent, DeltaInode, DeltaInodeMap, DeltaNode, ImageDelta, commit_delta_with_inode_map,
    commit_image_delta,
};
pub use dockerfile::{
    AddInstruction, ArgDecl, CommandForm, CopyInstruction, CopySource, DockerIgnore, Dockerfile,
    Healthcheck, Heredoc, Instruction, InstructionKind, KeyValue, ParserDirectives, RunInstruction,
    Stage, StageBase, expand_vars, expand_word,
};
pub use error::ImageError;
pub use executor::{
    AddArchiveBudgets, BaseImageResolver, DefaultBaseImageResolver, ExecutedStepRecord,
    ImageBuildExecutor, ImageBuildResult, RejectRunStepRunner, ResolvedBaseImage, RunStepContext,
    RunStepOutput, StepRunner,
};
pub use format::{
    DIRENT_RECORD_LEN, EXTENT_RECORD_LEN, IMAGE_HEADER_LEN, IMAGE_MAGIC, IMAGE_VERSION,
    INODE_RECORD_LEN, ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId,
    ImageXattr, InodeKind, MAX_TOTAL_XATTR_BYTES_PER_IMAGE, MAX_XATTR_NAME_LEN,
    MAX_XATTR_VALUE_LEN, MAX_XATTRS_PER_INODE, MODE_PERM_MASK, ROOT_INODE_ID,
    XATTR_SECURITY_CAPABILITY, encode_linux_rdev, validate_xattr_name, validate_xattr_value,
};
pub use gpu_layer::{
    DEFAULT_GPU_BIN_DIR, DEFAULT_GPU_DEVICE_MODE, DEFAULT_GPU_LIB_DIR, GpuDeviceNodeSpec,
    GpuLayerEntry, GpuLayerEntryKind, GpuLayerFileSource, GpuUserspaceLayerConfig,
    ingest_gpu_userspace_layer, ingest_gpu_userspace_layer_from_dir,
};
pub use ingest::{
    DEFAULT_SMALL_FILE_THRESHOLD, IngestMemoryBreakdown, IngestMemoryProfile, IngestOptions,
    IngestPhaseSample, IngestResult, IngestStats, ProcMemSnapshot, ingest_dir, ingest_docker_save,
    ingest_oci_dir, ingest_oci_tar, ingest_rootfs_tar, ingest_rootfs_tar_profiled,
    ingest_single_binary,
};
pub use mounts::{
    BindMountSpec, CacheMountSpec, CacheSharing, RunMount, TmpfsMountSpec, canonical_mount_string,
    parse_run_mount, parse_run_mounts,
};
pub use overlay::{
    ImageOverlay, OverlayCommitResult, OverlayExtentPatch, OverlayMetadataPatch, OverlayNodeMeta,
    OverlayPatchData, apply_overlay_to_image,
};
pub use reader::{DirEntryRef, ImageReader, MAX_SYMLINK_DEPTH, ResolvedExtent};
pub use receipt::{
    IMAGE_BUILD_RECEIPT_MAGIC, IMAGE_BUILD_RECEIPT_PAYLOAD_LEN, IMAGE_BUILD_RECEIPT_VERSION,
    ImageBuildReceipt, MIN_IMAGE_BUILD_RECEIPT_VERSION, is_image_build_receipt,
};
pub use recipe::{
    ImageBase, ImageRecipe, ImageStage, RVISOR_BLOB_BASE_PREFIX, RVISOR_IMAGE_BASE_PREFIX,
    RVISOR_SNAP_ID_BASE_PREFIX, RVISOR_SNAP_NAME_BASE_PREFIX, RecipeStep,
};
pub use registry::{
    HttpRegistryTransport, ImageRef, ImageReference, OciRegistryClient, PullOptions, PullResult,
    PullStats, RegistryAuth, RegistryHttpTransport, RegistryRequest, RegistryResponse,
    TargetPlatform, pull_oci_image,
};
pub use spec::{
    IMAGE_BUILD_FLAG_NO_CACHE, IMAGE_BUILD_SPEC_HEADER_LEN, IMAGE_BUILD_SPEC_MAGIC,
    IMAGE_BUILD_SPEC_VERSION, ImageBuildBase, ImageBuildSpec, MIN_IMAGE_BUILD_SPEC_VERSION,
};
pub use vivid_disk::{
    DEFAULT_ROOT_DISK_TOOL_TIMEOUT, EvictRootLowersStats, ROOT_DISK_BLOCK_SIZE, ROOT_LOWER_ALIGN,
    RootDiskOptions, RootDiskOverlayEntry, RootDiskOverlayKind, RootDiskStats, RootDiskTools,
    RootDiskWriter, RootLower, RootLowerCacheOptions, RootLowerStats, build_root_disk,
    build_root_disk_with_tools, build_root_lower, build_root_upper, ensure_root_lower,
    ensure_root_lower_with_options, evict_root_lowers, min_root_disk_size, root_disk_key,
    root_disk_tools, root_disk_tools_in, root_lower_key,
};

#[cfg(test)]
#[path = "lib_test.rs"]
mod format_reader_tests;
