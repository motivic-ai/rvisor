#![forbid(unsafe_code)]

//! Image-local ID filesystem format (`RVIM`) and OCI / `docker save` image ingestor.
//!
//! Stored images live in `rvisor-blob` as an [`IndexEnvelope`](rvisor_blob::IndexEnvelope) of
//! kind [`IndexKind::ImageIndex`](rvisor_blob::IndexKind::ImageIndex) whose `refs` table lists
//! every content-addressed data blob backing file extents, and whose binary payload encodes
//! flat, fixed-layout inode/dirent/extent tables with image-local inode IDs (`1..=N`, root `1`).

pub mod build;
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
pub mod overlay;
pub mod reader;
pub mod receipt;
pub mod registry;
pub mod spec;
pub mod vivid_disk;

pub use build::{
    BUILD_INDEX_HEADER_LEN, BUILD_INDEX_MAGIC, BUILD_INDEX_VERSION, BUILD_STEP_ENTRY_LEN,
    BuildContext, BuildIndex, BuildOptions, BuildPlan, BuildStagePlan, BuildStep, BuildStepKind,
    CopyFrom, CopySourceFs, MAX_PLAN_RETAINED_BYTES, MAX_STAGE_ARG_BYTES, MAX_STAGE_ARGS,
    MAX_STAGE_ENV_BYTES, MAX_STAGE_ENV_VARS, MAX_STAGE_WORKDIR_BYTES, MIN_BUILD_INDEX_VERSION,
    STEP_CACHE_KEY_DOMAIN, StepCacheKey, StepParent, compute_step_cache_key, ingest_build_context,
    ingest_build_context_with_ignore,
};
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
    MAX_XATTR_VALUE_LEN, MAX_XATTRS_PER_INODE, MIN_IMAGE_VERSION, MODE_PERM_MASK, ROOT_INODE_ID,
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
pub use overlay::{
    ImageOverlay, OverlayCommitResult, OverlayExtentPatch, OverlayMetadataPatch, OverlayNodeMeta,
    OverlayPatchData, apply_overlay_to_image,
};
pub use reader::{DirEntryRef, ImageReader, MAX_SYMLINK_DEPTH, ResolvedExtent};
pub use receipt::{
    IMAGE_BUILD_RECEIPT_MAGIC, IMAGE_BUILD_RECEIPT_PAYLOAD_LEN, IMAGE_BUILD_RECEIPT_VERSION,
    ImageBuildReceipt, MIN_IMAGE_BUILD_RECEIPT_VERSION, is_image_build_receipt,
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
mod format_reader_tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore};

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let pid = std::process::id();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-image-unit-{label}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn round_trip_sparse_file_symlinks_and_binary_search() {
        let tmp = TempDir::new("rt");
        let store = LocalDirStore::open(&tmp.path).expect("open store");

        let (blob_id, _) = store.put_data(b"HEADTAIL").expect("put data");

        // string pool: "dir" (0..3), "loop_a" (3..9), "loop_b" (9..15), "sparse.bin" (15..25),
        // "sym" (25..28), "/dir/sparse.bin" (28..43), "/loop_b" (43..50), "/loop_a" (50..57)
        let mut pool = Vec::new();
        let mut push_str = |s: &[u8]| -> (u32, u32) {
            let off = pool.len() as u32;
            pool.extend_from_slice(s);
            (off, s.len() as u32)
        };
        let (n_dir, l_dir) = push_str(b"dir");
        let (n_loop_a, l_loop_a) = push_str(b"loop_a");
        let (n_loop_b, l_loop_b) = push_str(b"loop_b");
        let (n_sparse, l_sparse) = push_str(b"sparse.bin");
        let (n_sym, l_sym) = push_str(b"sym");
        let (t_sym, tl_sym) = push_str(b"/dir/sparse.bin");
        let (t_loop_a, tl_loop_a) = push_str(b"/loop_b");
        let (t_loop_b, tl_loop_b) = push_str(b"/loop_a");

        // Inodes: 1=root, 2=dir, 3=sparse.bin (size 20: 0..4="HEAD", 4..16=zeros, 16..20="TAIL"),
        // 4=sym -> /dir/sparse.bin, 5=loop_a -> /loop_b, 6=loop_b -> /loop_a
        let inodes = vec![
            ImageInode {
                id: ImageInodeId(1),
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 123,
                nlink: 3,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 4,
            },
            ImageInode {
                id: ImageInodeId(2),
                kind: InodeKind::Directory,
                mode: 0o750,
                uid: 1000,
                gid: 1000,
                size: 0,
                mtime_sec: 1_700_000_001,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 4,
                data_len: 1,
            },
            ImageInode {
                id: ImageInodeId(3),
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 1000,
                gid: 1000,
                size: 20,
                mtime_sec: 1_700_000_002,
                mtime_nsec: 500,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 2,
            },
            ImageInode {
                id: ImageInodeId(4),
                kind: InodeKind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                size: u64::from(tl_sym),
                mtime_sec: 1_700_000_003,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: t_sym,
                data_len: tl_sym,
            },
            ImageInode {
                id: ImageInodeId(5),
                kind: InodeKind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                size: u64::from(tl_loop_a),
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: t_loop_a,
                data_len: tl_loop_a,
            },
            ImageInode {
                id: ImageInodeId(6),
                kind: InodeKind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                size: u64::from(tl_loop_b),
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: t_loop_b,
                data_len: tl_loop_b,
            },
        ];

        // Sorted dirents: root = ["dir", "loop_a", "loop_b", "sym"]; dir = ["sparse.bin"]
        let dirents = vec![
            ImageDirent {
                name_offset: n_dir,
                name_len: l_dir,
                child: ImageInodeId(2),
                kind: InodeKind::Directory,
            },
            ImageDirent {
                name_offset: n_loop_a,
                name_len: l_loop_a,
                child: ImageInodeId(5),
                kind: InodeKind::Symlink,
            },
            ImageDirent {
                name_offset: n_loop_b,
                name_len: l_loop_b,
                child: ImageInodeId(6),
                kind: InodeKind::Symlink,
            },
            ImageDirent {
                name_offset: n_sym,
                name_len: l_sym,
                child: ImageInodeId(4),
                kind: InodeKind::Symlink,
            },
            ImageDirent {
                name_offset: n_sparse,
                name_len: l_sparse,
                child: ImageInodeId(3),
                kind: InodeKind::Regular,
            },
        ];

        let extents = vec![
            ImageExtent {
                file_offset: 0,
                ref_index: 0,
                blob_offset: 0,
                len: 4,
            },
            ImageExtent {
                file_offset: 16,
                ref_index: 0,
                blob_offset: 4,
                len: 4,
            },
        ];

        let index = ImageIndex {
            config: ImageConfig {
                entrypoint: vec!["/bin/sh".into()],
                cmd: vec!["-c".into(), "echo hi".into()],
                env: vec!["PATH=/bin".into()],
                working_dir: "/dir".into(),
                user: "1000:1000".into(),
            },
            refs: vec![blob_id],
            inodes,
            dirents,
            extents,
            string_pool: pool,
            xattrs: Default::default(),
        };

        let env = index.to_envelope().expect("to_envelope");
        let (image_id, _) = store.put_index(&env).expect("put_index");

        let reader = ImageReader::load(&store, &image_id).expect("load");
        assert_eq!(reader.image_id(), image_id);
        assert_eq!(reader.root_inode(), ImageInodeId(1));
        assert_eq!(reader.inode_count(), 6);
        assert_eq!(reader.config().working_dir, "/dir");

        assert_eq!(
            reader.resolve_path("/sym").unwrap(),
            Some(ImageInodeId(4)),
            "resolve_path should not follow final symlink"
        );
        assert_eq!(
            reader.resolve_path_follow("/sym", true).unwrap(),
            Some(ImageInodeId(3)),
            "resolve_path_follow should follow final symlink"
        );
        assert_eq!(
            reader.readlink(ImageInodeId(4)).unwrap(),
            b"/dir/sparse.bin"
        );
        assert!(matches!(
            reader.resolve_path_follow("/loop_a", true),
            Err(ImageError::SymlinkLoop)
        ));

        // Full sparse read and sub-range reads across hole boundaries.
        let full = reader.read_file(&store, ImageInodeId(3)).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"HEAD");
        expected.extend_from_slice(&[0u8; 12]);
        expected.extend_from_slice(b"TAIL");
        assert_eq!(full, expected);

        assert_eq!(
            reader
                .read_file_range(&store, ImageInodeId(3), 2, 16)
                .unwrap(),
            &expected[2..18]
        );
        assert_eq!(
            reader
                .read_file_range(&store, ImageInodeId(3), 6, 6)
                .unwrap(),
            vec![0u8; 6]
        );
        assert_eq!(
            reader
                .read_file_range(&store, ImageInodeId(3), 18, 100)
                .unwrap(),
            b"IL"
        );
        assert!(
            reader
                .read_file_range(&store, ImageInodeId(3), 20, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reject_wrong_envelope_kind_and_corrupt_payloads() {
        let wrong_env = IndexEnvelope::new(IndexKind::Manifest, vec![], vec![]);
        assert!(matches!(
            ImageIndex::from_envelope(&wrong_env),
            Err(ImageError::UnexpectedIndexKind(IndexKind::Manifest))
        ));

        // Empty / truncated header
        assert!(matches!(
            ImageIndex::decode_payload(vec![], &[]),
            Err(ImageError::BufferTooShort { .. })
        ));
        // Wrong magic
        let mut bad_magic = vec![0u8; IMAGE_HEADER_LEN];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(matches!(
            ImageIndex::decode_payload(vec![], &bad_magic),
            Err(ImageError::InvalidMagic { .. })
        ));
        // Unsupported version
        let mut bad_ver = vec![0u8; IMAGE_HEADER_LEN];
        bad_ver[0..4].copy_from_slice(&IMAGE_MAGIC);
        bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert!(matches!(
            ImageIndex::decode_payload(vec![], &bad_ver),
            Err(ImageError::UnsupportedVersion(99))
        ));
        // Massive inode_count must fail cleanly without OOM/panic
        let mut huge = vec![0u8; IMAGE_HEADER_LEN];
        huge[0..4].copy_from_slice(&IMAGE_MAGIC);
        huge[4..6].copy_from_slice(&IMAGE_VERSION.to_le_bytes());
        huge[8..12].copy_from_slice(&1u32.to_le_bytes());
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(ImageIndex::decode_payload(vec![], &huge).is_err());
    }
}
