#![forbid(unsafe_code)]

//! Snapshot manifest (`IndexKind::Manifest`) and table image index
//! (`IndexKind::TableImageIndex`) binary codecs and validation (Package S1 & Issue #100).
//!
//! # Envelope Reference Rule
//! Every GC-rooted [`BlobId`] (`table_images`, `memory_tree_root`, `fs_roots`,
//! `gpu_meta`, and every data blob inside a [`TableImageIndex`]) MUST live in
//! [`IndexEnvelope::refs`] and be addressed by `u32` `ref_index` inside the
//! payload so garbage collection and replication traverse blob graphs from
//! envelope headers alone. `parent_manifest` is lineage provenance only and is
//! encoded strictly inline in the payload (never in `IndexEnvelope::refs`) so
//! dropping a parent snapshot immediately makes parent-only blobs collectable
//! (Issue #100).

use std::collections::{HashMap, HashSet};

use rvisor_blob::{BlobId, BlobMeta, BlobSlice, BlobStore, IndexEnvelope, IndexKind, split_fixed};
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{
    FpExtState, MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES, PlainSigAction, ProcessSnapshotState,
    QueuedSigInfo, RLIM_NLIMITS, RLimit, RestartRecord, SnapshotClocks, TASK_COMM_LEN, TaskFpState,
    TaskGeneralRegs, TaskPrivateState,
};
use rvisor_protocol::{HostArch, JobId};

use crate::cpu_compat::GuestCpuFeatures;
use crate::error::SnapshotError;

/// Binary magic header for a [`SnapshotManifest`] payload (`"RVSM"`).
pub const SNAPSHOT_MANIFEST_MAGIC: [u8; 4] = *b"RVSM";

/// Current wire version for [`SnapshotManifest`] payloads. Version 2 added
/// [`CapturedTaskState::process`] to every live task record. Version 3 marks
/// image-root snapshots, preventing older restorers from treating image files as anonymous memory.
/// Version 4 adds the volume-mounts section (written only when non-empty).
pub const SNAPSHOT_MANIFEST_VERSION: u16 = 4;
pub(crate) const LAST_VERSION_WITHOUT_VOLUME_MOUNTS: u16 = 3;
pub(crate) const LAST_VERSION_WITHOUT_IMAGE_FILES: u16 = 2;
/// Filesystem root whose blob is a complete RVIM image index.
pub const RVIM_FS_KIND: &str = "image_rvim";

/// Minimum supported wire version for [`SnapshotManifest`] payloads. A version 1
/// manifest without live tasks still loads; one with live tasks is refused, since
/// restoring it would silently drop their signal state.
pub const MIN_SNAPSHOT_MANIFEST_VERSION: u16 = 1;

const FIRST_VERSION_WITH_PROCESS_STATE: u16 = 2;

/// Manifest header flag: `parent_manifest` is stored strictly inline as raw provenance bytes
/// (`1 + 33` bytes) rather than interned in `IndexEnvelope::refs` (Issue #100 GC independence).
const MANIFEST_FLAG_INLINE_PARENT: u16 = 1 << 0;
/// Manifest header flag: payload ends with captured [`CapturedTaskState`] records for live
/// multi-arch (`arm64` / `x86_64`) task execution restore.
const MANIFEST_FLAG_HAS_LIVE_TASKS: u16 = 1 << 1;
/// Manifest header flag: payload carries a recorded [`GuestCpuFeatures`] descriptor for
/// restore-time host CPU compatibility validation (Issue #457).
const MANIFEST_FLAG_HAS_GUEST_CPU: u16 = 1 << 2;
/// Manifest header flag: payload carries an opaque serialized `/run/rvisor` guestfs state
/// blob (`GuestFsSnapshotState`) for carrying open `/run/rvisor/*` FDs, signal
/// registrations, holds, and pending transactions across restore/clone (Issue #659).
const MANIFEST_FLAG_HAS_GUESTFS_STATE: u16 = 1 << 3;
/// Manifest header flag: every [`CapturedTaskState`] record in `live_tasks` carries
/// an optional extended FP/XSAVE state tail (`FpExtState`, Issue #1382).
const MANIFEST_FLAG_HAS_FP_EXT: u16 = 1 << 4;
const MANIFEST_KNOWN_FLAGS: u16 = MANIFEST_FLAG_INLINE_PARENT
    | MANIFEST_FLAG_HAS_LIVE_TASKS
    | MANIFEST_FLAG_HAS_GUEST_CPU
    | MANIFEST_FLAG_HAS_GUESTFS_STATE
    | MANIFEST_FLAG_HAS_FP_EXT;

/// Binary magic header for a [`TableImageIndex`] payload (`"RVTI"`).
pub const TABLE_IMAGE_INDEX_MAGIC: [u8; 4] = *b"RVTI";

/// Current wire version for [`TableImageIndex`] payloads.
pub const TABLE_IMAGE_INDEX_VERSION: u16 = 1;

/// Maximum total byte length allowed when reassembling a table image or delta
/// chain from [`TableImageIndex`] slices (512 MiB; guards against crafted OOM).
pub const MAX_TABLE_IMAGE_BYTES: usize = 512 * 1024 * 1024;

/// Maximum number of [`BlobSlice`] entries allowed in a single table image or
/// across a [`TableImageIndex`] (guards against crafted metadata floods).
pub const MAX_TABLE_IMAGE_SLICES: usize = 65_536;

const NO_REF: u32 = u32::MAX;

/// Bitflags naming the logical parts a snapshot manifest carries. A capture
/// records the parts it was asked for, except [`Self::FILESYSTEM`] next to
/// [`Self::MEMORY`] when it was given no table images or filesystem roots.
///
/// - At least one of [`Self::FILESYSTEM`] and [`Self::MEMORY`] is set.
/// - [`Self::FILESYSTEM`] without [`Self::MEMORY`] is a filesystem-only image
///   (cold boot).
/// - [`Self::GPU`] **must** fail validation unless [`Self::MEMORY`] is also set.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct SnapshotParts(pub u32);

impl SnapshotParts {
    /// Filesystem roots and table images.
    pub const FILESYSTEM: Self = Self(1 << 0);
    /// Guest address-space and file-cache memory extent tree.
    pub const MEMORY: Self = Self(1 << 1);
    /// GPU device driver state and GPU memory extent tree (requires [`Self::MEMORY`]).
    pub const GPU: Self = Self(1 << 2);

    /// Bitmask of all defined part flags.
    pub const KNOWN_MASK: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0 | Self::GPU.0);

    /// Filesystem-only image (`FILESYSTEM`).
    pub const FS_ONLY: Self = Self::FILESYSTEM;

    /// Standard memory + filesystem snapshot (`FILESYSTEM | MEMORY`).
    pub const FS_AND_MEMORY: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0);

    /// Full GPU sandbox snapshot (`FILESYSTEM | MEMORY | GPU`).
    pub const ALL: Self = Self::KNOWN_MASK;

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if this manifest is a filesystem-only image (valid
    /// `FILESYSTEM` without `MEMORY` or `GPU`).
    #[inline]
    pub const fn is_filesystem_only_image(self) -> bool {
        self.0 == Self::FILESYSTEM.0
    }

    /// Enforce the part invariants:
    /// 1. Reject unknown bits.
    /// 2. Require [`Self::FILESYSTEM`] or [`Self::MEMORY`].
    /// 3. Reject [`Self::GPU`] without [`Self::MEMORY`].
    pub const fn validate(self) -> Result<(), SnapshotError> {
        if (self.0 & !Self::KNOWN_MASK.0) != 0 {
            return Err(SnapshotError::InvalidParts(
                "unknown SnapshotParts bits set",
            ));
        }
        if !self.contains(Self::FILESYSTEM) && !self.contains(Self::MEMORY) {
            return Err(SnapshotError::InvalidParts(
                "SnapshotParts needs FILESYSTEM or MEMORY",
            ));
        }
        if self.contains(Self::GPU) && !self.contains(Self::MEMORY) {
            return Err(SnapshotError::InvalidParts(
                "SnapshotParts::GPU requires SnapshotParts::MEMORY",
            ));
        }
        Ok(())
    }
}

/// Snapshot capture / layout mode recorded in a manifest.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SnapshotMode {
    /// Self-contained rewrite of all live data into fresh blobs starting a new
    /// family arena with zero dependency on earlier families.
    Full = 0,
    /// Incremental write (only dirty extents packed into new data blobs and
    /// changed CoW tree paths rewritten), still read as a whole without walking
    /// parent manifests.
    #[default]
    Delta = 1,
}

impl SnapshotMode {
    pub fn from_u8(v: u8) -> Result<Self, SnapshotError> {
        match v {
            0 => Ok(Self::Full),
            1 => Ok(Self::Delta),
            other => Err(SnapshotError::InvalidManifest(format!(
                "unknown SnapshotMode discriminant {other}"
            ))),
        }
    }
}

/// Persistence representation used for a table inside a snapshot.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TablePersistMode {
    #[default]
    Full = 0,
    Delta = 1,
}

impl TablePersistMode {
    fn from_u8(v: u8) -> Result<Self, SnapshotError> {
        match v {
            0 => Ok(Self::Full),
            1 => Ok(Self::Delta),
            other => Err(SnapshotError::InvalidManifest(format!(
                "unknown TablePersistMode discriminant {other}"
            ))),
        }
    }
}

/// Guest clock snapshot captured at a stop-the-world safe point.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct SavedClocks {
    pub monotonic_ns: u64,
    pub realtime_ns: u64,
    pub boottime_ns: u64,
}

impl From<SnapshotClocks> for SavedClocks {
    #[inline]
    fn from(c: SnapshotClocks) -> Self {
        Self {
            monotonic_ns: c.monotonic_ns,
            realtime_ns: c.realtime_ns,
            boottime_ns: c.boottime_ns,
        }
    }
}

impl From<SavedClocks> for SnapshotClocks {
    #[inline]
    fn from(c: SavedClocks) -> Self {
        Self {
            monotonic_ns: c.monotonic_ns,
            realtime_ns: c.realtime_ns,
            boottime_ns: c.boottime_ns,
        }
    }
}

/// Reference to a single columnar table's [`TableImageIndex`] blob inside a
/// [`SnapshotManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableImageRef {
    pub table_name: String,
    pub kind_id: u16,
    pub schema_version: u32,
    pub schema_digest: u64,
    pub persist_mode: TablePersistMode,
    /// `IndexKind::TableImageIndex` blob stored in the manifest's `refs` list.
    pub image_blob: BlobId,
}

/// Filesystem mount root reference inside a [`SnapshotManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsRootRef {
    pub mount_path: String,
    pub fs_kind: String,
    /// Root index or image blob stored in the manifest's `refs` list.
    pub root_blob: BlobId,
    /// Held volume lease epoch (`0` for non-volume local mounts).
    pub lease_epoch: u64,
}

/// GPU device and memory metadata carried when [`SnapshotParts::GPU`] is set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuSnapshotMeta {
    pub card_model: String,
    pub driver_version: String,
    pub slice_profile: String,
    pub config_flags: u64,
    /// Opaque driver checkpoint bytes stored as a data/index blob in `refs`.
    pub driver_state_blob: BlobId,
    /// Optional GPU memory [`IndexKind::ExtentTreeNode`] root in `refs`.
    pub gpu_memory_tree_root: Option<BlobId>,
}

/// Serialized VMA descriptor stored in a memory manifest so lazy restore
/// recreates exact virtual address layout and protections.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VmaSnapshotDesc {
    pub start: u64,
    pub len: u64,
    pub prot: u8,
    pub kind: u8,
    pub flags: u32,
    /// Backing `FileContent` logical `object_id` when file-backed (`None` for anonymous).
    pub file_object_id: Option<u64>,
    pub file_offset: u64,
}

/// Serialized address-space descriptor stored in a memory manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemorySpaceDesc {
    pub object_id: u64,
    pub brk_start: u64,
    pub brk_current: u64,
    pub vmas: Vec<VmaSnapshotDesc>,
}

/// Serialized `FileContent` descriptor stored in a snapshot manifest.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FileContentDesc {
    pub object_id: u64,
    pub size: u64,
}

/// Captured live task execution state persisted alongside a [`SnapshotManifest`] so a
/// restored sandbox can resume live vCPU execution directly into `run_task_loop` with
/// bit-for-bit GPR, FP/SIMD/FXSAVE, syscall-restart, and private task state on both
/// `arm64` and `x86_64`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedTaskState {
    pub tid: u32,
    pub tgid: u32,
    pub address_space_object_id: u64,
    pub general_regs: TaskGeneralRegs,
    pub fp_state: TaskFpState,
    /// Optional extended FP/XSAVE state beyond the 528-byte `TaskFpState`
    /// (`None` on arm64, FXSAVE-only hosts, or tasks with no extended state).
    pub fp_ext: Option<FpExtState>,
    pub restart_record: RestartRecord,
    pub private_state: TaskPrivateState,
    /// Signal dispositions, pending signals, limits and identity of the task's process.
    pub process: ProcessSnapshotState,
}

/// A mounted shared volume recorded in a version 4 [`SnapshotManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeMountManifestEntry {
    pub volume_id: u64,
    pub mount_path: String,
    pub read_only: bool,
    pub state_blob: Option<BlobId>,
}

/// Complete snapshot manifest persisted as [`IndexEnvelope`] of kind
/// [`IndexKind::Manifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotManifest {
    pub format_version: u16,
    pub schema_epoch: u32,
    pub min_build: u32,
    pub arch: HostArch,
    pub job_id: JobId,
    pub parts: SnapshotParts,
    pub mode: SnapshotMode,
    /// `true` for durable manifests (stop, fork, template, pass) which MUST NOT
    /// contain TLS session secrets; `false` for one-shot transient manifests
    /// (move, in-place upgrade).
    pub durable: bool,
    /// Family arena identifier (Issue #100). `Full` snapshots start a fresh
    /// family and release any hold on earlier families.
    pub family_id: u64,
    /// Optional parent manifest for provenance/lineage only — **NEVER read on
    /// restore** and **NEVER placed in `IndexEnvelope::refs`**. Always `None` on `Full` snapshots.
    pub parent_manifest: Option<BlobId>,
    pub sandbox_epoch: u64,
    pub saved_clocks: SavedClocks,
    pub table_entries: Vec<TableImageRef>,
    /// Single self-contained [`IndexKind::ExtentTreeNode`] root naming every
    /// live memory/file extent directly (present when `parts` includes `MEMORY`,
    /// or `Some` for file extents when present).
    pub memory_tree_root: Option<BlobId>,
    pub memory_spaces: Vec<MemorySpaceDesc>,
    pub file_contents: Vec<FileContentDesc>,
    pub fs_roots: Vec<FsRootRef>,
    /// Present if and only if `parts.contains(SnapshotParts::GPU)`.
    pub gpu_meta: Option<GpuSnapshotMeta>,
    /// Ephemeral TLS / session secrets allowed ONLY when `durable == false`.
    pub transient_secrets: Option<Vec<u8>>,
    /// Captured live task execution contexts (registers, FP/FXSAVE, restart record,
    /// private state) for direct live-guest restore into `run_task_loop`.
    pub live_tasks: Vec<CapturedTaskState>,
    /// Guest-observable CPU feature descriptor captured at boot and validated on restore
    /// (`host_cpu_features().is_superset_of(&recorded)`, Issue #457). `None` for legacy
    /// manifests or captures taken without CPU feature metadata.
    pub guest_cpu: Option<GuestCpuFeatures>,
    /// Optional serialized `/run/rvisor` guestfs state (`GuestFsSnapshotState` wire bytes)
    /// carrying open `/run/rvisor/*` FDs, signal registrations, active holds, and pending
    /// transactions across snapshot/restore (Issue #659). `None` for legacy manifests or
    /// snapshots with no guestfs state to carry.
    pub guestfs_state: Option<Vec<u8>>,
    /// Mounted shared volumes (present iff `format_version >= 4`).
    pub volume_mounts: Vec<VolumeMountManifestEntry>,
}

impl SnapshotManifest {
    /// Validate all structural, part-flag, durability, and mode invariants.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if !(MIN_SNAPSHOT_MANIFEST_VERSION..=SNAPSHOT_MANIFEST_VERSION)
            .contains(&self.format_version)
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "unsupported manifest format_version {}",
                self.format_version
            )));
        }
        if self.format_version < FIRST_VERSION_WITH_PROCESS_STATE && !self.live_tasks.is_empty() {
            return Err(v1_live_tasks_refused());
        }
        for task in &self.live_tasks {
            if let Some(ref ext) = task.fp_ext {
                if ext.feature_mask == 0 {
                    return Err(SnapshotError::InvalidManifest(
                        "CapturedTaskState fp_ext feature_mask must be non-zero when present"
                            .into(),
                    ));
                }
                if ext.tail.len() < MIN_FP_EXT_TAIL_BYTES {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "CapturedTaskState fp_ext tail length {} is smaller than the {MIN_FP_EXT_TAIL_BYTES}-byte XSAVE header",
                        ext.tail.len()
                    )));
                }
                if ext.tail.len() > MAX_FP_EXT_TAIL_BYTES {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "CapturedTaskState fp_ext tail length {} exceeds max {MAX_FP_EXT_TAIL_BYTES}",
                        ext.tail.len()
                    )));
                }
            }
        }
        self.parts.validate()?;

        if self.durable && self.transient_secrets.is_some() {
            return Err(SnapshotError::TransientSecretsForbiddenInDurable);
        }

        if self.parts.contains(SnapshotParts::GPU) && self.gpu_meta.is_none() {
            return Err(SnapshotError::InvalidManifest(
                "SnapshotParts::GPU is set but gpu_meta is None".into(),
            ));
        }
        if !self.parts.contains(SnapshotParts::GPU) && self.gpu_meta.is_some() {
            return Err(SnapshotError::InvalidManifest(
                "gpu_meta is present but SnapshotParts::GPU is not set".into(),
            ));
        }

        if !self.parts.contains(SnapshotParts::MEMORY) && !self.memory_spaces.is_empty() {
            return Err(SnapshotError::InvalidManifest(
                "memory_spaces present without SnapshotParts::MEMORY".into(),
            ));
        }

        let has_image = self.fs_roots.iter().any(|r| r.fs_kind == RVIM_FS_KIND);
        for vma in self.memory_spaces.iter().flat_map(|s| &s.vmas) {
            if let Some(oid) = vma.file_object_id
                && crate::extent_tree::is_image_file(oid)
                && (self.format_version <= LAST_VERSION_WITHOUT_IMAGE_FILES
                    || !has_image
                    || crate::extent_tree::image_file_inode(oid).is_none())
            {
                return Err(SnapshotError::InvalidManifest(
                    "invalid image inode reference or missing image root".into(),
                ));
            }
        }
        if has_image && self.format_version <= LAST_VERSION_WITHOUT_IMAGE_FILES {
            return Err(SnapshotError::InvalidManifest(format!(
                "an {RVIM_FS_KIND} root needs manifest version {} or later, got {}",
                LAST_VERSION_WITHOUT_IMAGE_FILES + 1,
                self.format_version
            )));
        }

        if self.mode == SnapshotMode::Full && self.parent_manifest.is_some() {
            return Err(SnapshotError::InvalidManifest(
                "Full snapshot manifest must not reference parent_manifest (fresh family)".into(),
            ));
        }

        if let Some(ref guest_cpu) = self.guest_cpu
            && guest_cpu.arch() != self.arch
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "manifest arch {:?} does not match guest_cpu arch {:?}",
                self.arch,
                guest_cpu.arch()
            )));
        }

        if self.format_version > LAST_VERSION_WITHOUT_VOLUME_MOUNTS {
            if self.volume_mounts.is_empty() {
                return Err(SnapshotError::InvalidManifest(format!(
                    "manifest version {} requires a non-empty volume_mounts section",
                    self.format_version
                )));
            }
        } else if !self.volume_mounts.is_empty() {
            return Err(SnapshotError::InvalidManifest(format!(
                "volume_mounts needs manifest version {} or later, got {}",
                LAST_VERSION_WITHOUT_VOLUME_MOUNTS + 1,
                self.format_version
            )));
        }

        let mut seen_mount_paths = HashSet::with_capacity(self.volume_mounts.len());
        for vm in &self.volume_mounts {
            validate_volume_mount_path(&vm.mount_path)?;
            if !seen_mount_paths.insert(vm.mount_path.as_str()) {
                return Err(SnapshotError::InvalidManifest(format!(
                    "duplicate volume mount path {:?}",
                    vm.mount_path
                )));
            }
            if vm.state_blob == Some(BlobId::ZERO) {
                return Err(SnapshotError::InvalidManifest(format!(
                    "volume mount {:?} has zero state_blob",
                    vm.mount_path
                )));
            }
        }

        Ok(())
    }

    /// Encode this manifest into an [`IndexEnvelope`] of kind
    /// [`IndexKind::Manifest`]. Every referenced [`BlobId`] is placed in
    /// `envelope.refs` and referenced by `u32` `ref_index` inside the payload.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, SnapshotError> {
        self.validate()?;

        let mut refs = RefTable::new();
        let mut p = Vec::new();
        let mut flags = MANIFEST_FLAG_INLINE_PARENT;
        let has_fp_ext = self.live_tasks.iter().any(|t| t.fp_ext.is_some());
        if !self.live_tasks.is_empty() {
            flags |= MANIFEST_FLAG_HAS_LIVE_TASKS;
        }
        if has_fp_ext {
            flags |= MANIFEST_FLAG_HAS_FP_EXT;
        }
        if self.guest_cpu.is_some() {
            flags |= MANIFEST_FLAG_HAS_GUEST_CPU;
        }
        if self.guestfs_state.is_some() {
            flags |= MANIFEST_FLAG_HAS_GUESTFS_STATE;
        }
        p.extend_from_slice(&SNAPSHOT_MANIFEST_MAGIC);
        p.extend_from_slice(&self.format_version.to_le_bytes());
        p.extend_from_slice(&flags.to_le_bytes());
        p.extend_from_slice(&self.schema_epoch.to_le_bytes());
        p.extend_from_slice(&self.min_build.to_le_bytes());
        p.push(self.arch as u8);
        p.push(self.mode as u8);
        p.push(u8::from(self.durable));
        p.push(0u8); // reserved
        p.extend_from_slice(&self.job_id.to_le_bytes());
        p.extend_from_slice(&self.parts.0.to_le_bytes());
        p.extend_from_slice(&self.family_id.to_le_bytes());
        p.extend_from_slice(&self.sandbox_epoch.to_le_bytes());

        // Saved clocks
        p.extend_from_slice(&self.saved_clocks.monotonic_ns.to_le_bytes());
        p.extend_from_slice(&self.saved_clocks.realtime_ns.to_le_bytes());
        p.extend_from_slice(&self.saved_clocks.boottime_ns.to_le_bytes());

        // Parent provenance is encoded strictly inline (NEVER in `envelope.refs`) so GC
        // never pins ancestor manifests/blobs when a parent snapshot is dropped (Issue #100).
        match self.parent_manifest {
            Some(pid) => {
                p.push(1u8);
                p.extend_from_slice(&pid.to_bytes());
            }
            None => {
                p.push(0u8);
                p.extend_from_slice(&[0u8; BlobId::WIRE_LEN]);
            }
        }
        let mem_tree_ref = refs.intern_opt(self.memory_tree_root)?;
        p.extend_from_slice(&mem_tree_ref.to_le_bytes());

        // Table entries
        write_len_u32(&mut p, self.table_entries.len(), "table_entries")?;
        for entry in &self.table_entries {
            write_str(&mut p, &entry.table_name, "table_name")?;
            p.extend_from_slice(&entry.kind_id.to_le_bytes());
            p.extend_from_slice(&entry.schema_version.to_le_bytes());
            p.extend_from_slice(&entry.schema_digest.to_le_bytes());
            p.push(entry.persist_mode as u8);
            let idx = refs.intern(entry.image_blob)?;
            p.extend_from_slice(&idx.to_le_bytes());
        }

        // Memory space descriptors
        write_len_u32(&mut p, self.memory_spaces.len(), "memory_spaces")?;
        for space in &self.memory_spaces {
            p.extend_from_slice(&space.object_id.to_le_bytes());
            p.extend_from_slice(&space.brk_start.to_le_bytes());
            p.extend_from_slice(&space.brk_current.to_le_bytes());
            write_len_u32(&mut p, space.vmas.len(), "vmas")?;
            for vma in &space.vmas {
                p.extend_from_slice(&vma.start.to_le_bytes());
                p.extend_from_slice(&vma.len.to_le_bytes());
                p.push(vma.prot);
                p.push(vma.kind);
                p.extend_from_slice(&vma.flags.to_le_bytes());
                match vma.file_object_id {
                    Some(fid) => {
                        p.push(1u8);
                        p.extend_from_slice(&fid.to_le_bytes());
                    }
                    None => {
                        p.push(0u8);
                        p.extend_from_slice(&0u64.to_le_bytes());
                    }
                }
                p.extend_from_slice(&vma.file_offset.to_le_bytes());
            }
        }

        // File content descriptors
        write_len_u32(&mut p, self.file_contents.len(), "file_contents")?;
        for fc in &self.file_contents {
            p.extend_from_slice(&fc.object_id.to_le_bytes());
            p.extend_from_slice(&fc.size.to_le_bytes());
        }

        // Filesystem roots
        write_len_u32(&mut p, self.fs_roots.len(), "fs_roots")?;
        for root in &self.fs_roots {
            write_str(&mut p, &root.mount_path, "fs_root.mount_path")?;
            write_str(&mut p, &root.fs_kind, "fs_root.fs_kind")?;
            let idx = refs.intern(root.root_blob)?;
            p.extend_from_slice(&idx.to_le_bytes());
            p.extend_from_slice(&root.lease_epoch.to_le_bytes());
        }

        // GPU metadata (optional)
        match &self.gpu_meta {
            None => p.push(0u8),
            Some(gpu) => {
                p.push(1u8);
                write_str(&mut p, &gpu.card_model, "gpu.card_model")?;
                write_str(&mut p, &gpu.driver_version, "gpu.driver_version")?;
                write_str(&mut p, &gpu.slice_profile, "gpu.slice_profile")?;
                p.extend_from_slice(&gpu.config_flags.to_le_bytes());
                let state_idx = refs.intern(gpu.driver_state_blob)?;
                let mem_idx = refs.intern_opt(gpu.gpu_memory_tree_root)?;
                p.extend_from_slice(&state_idx.to_le_bytes());
                p.extend_from_slice(&mem_idx.to_le_bytes());
            }
        }

        // Transient secrets (only ever present when durable == false)
        match &self.transient_secrets {
            None => p.push(0u8),
            Some(bytes) => {
                p.push(1u8);
                write_len_u32(&mut p, bytes.len(), "transient_secrets")?;
                p.extend_from_slice(bytes);
            }
        }

        // Captured live task states (present when MANIFEST_FLAG_HAS_LIVE_TASKS is set)
        if !self.live_tasks.is_empty() {
            write_len_u32(&mut p, self.live_tasks.len(), "live_tasks")?;
            for task in &self.live_tasks {
                encode_captured_task_state(&mut p, task, has_fp_ext);
            }
        }

        // Recorded guest CPU features (present when MANIFEST_FLAG_HAS_GUEST_CPU is set)
        if let Some(ref guest_cpu) = self.guest_cpu {
            let encoded = guest_cpu.encode_bytes();
            write_len_u32(&mut p, encoded.len(), "guest_cpu")?;
            p.extend_from_slice(&encoded);
        }

        // Serialized `/run/rvisor` guestfs state (present when MANIFEST_FLAG_HAS_GUESTFS_STATE is set)
        if let Some(ref guestfs_state) = self.guestfs_state {
            write_len_u32(&mut p, guestfs_state.len(), "guestfs_state")?;
            p.extend_from_slice(guestfs_state);
        }

        // Mounted shared volumes (present iff format_version >= 4)
        if self.format_version > LAST_VERSION_WITHOUT_VOLUME_MOUNTS {
            write_len_u32(&mut p, self.volume_mounts.len(), "volume_mounts")?;
            for vm in &self.volume_mounts {
                p.extend_from_slice(&vm.volume_id.to_le_bytes());
                write_str(&mut p, &vm.mount_path, "volume_mount.mount_path")?;
                p.push(u8::from(vm.read_only));
                let state_ref = refs.intern_opt(vm.state_blob)?;
                p.extend_from_slice(&state_ref.to_le_bytes());
            }
        }

        Ok(IndexEnvelope::new(IndexKind::Manifest, refs.into_vec(), p))
    }

    /// Decode and validate a [`SnapshotManifest`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, SnapshotError> {
        if env.kind != IndexKind::Manifest {
            return Err(SnapshotError::InvalidManifest(format!(
                "expected IndexKind::Manifest, got {:?}",
                env.kind
            )));
        }
        let mut r = PayloadReader::new(&env.payload);
        let magic = r.read_bytes(4)?;
        if magic != SNAPSHOT_MANIFEST_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid SnapshotManifest magic".into(),
            ));
        }
        let format_version = r.read_u16()?;
        if !(MIN_SNAPSHOT_MANIFEST_VERSION..=SNAPSHOT_MANIFEST_VERSION).contains(&format_version) {
            return Err(SnapshotError::InvalidManifest(format!(
                "unsupported SnapshotManifest version {format_version} (this build reads \
                 {MIN_SNAPSHOT_MANIFEST_VERSION}..={SNAPSHOT_MANIFEST_VERSION}; take a new snapshot)"
            )));
        }
        let flags = r.read_u16()?;
        if (flags & !MANIFEST_KNOWN_FLAGS) != 0 {
            return Err(SnapshotError::InvalidManifest(format!(
                "unknown SnapshotManifest flags {flags:#x}"
            )));
        }
        let schema_epoch = r.read_u32()?;
        let min_build = r.read_u32()?;
        let arch = match r.read_u8()? {
            1 => HostArch::Arm64,
            2 => HostArch::X86_64,
            other => {
                return Err(SnapshotError::InvalidManifest(format!(
                    "unknown HostArch discriminant {other}"
                )));
            }
        };
        let mode = SnapshotMode::from_u8(r.read_u8()?)?;
        let durable = read_bool(&mut r, "durable")?;
        let reserved = r.read_u8()?;
        if reserved != 0 {
            return Err(SnapshotError::InvalidManifest(
                "non-zero reserved byte in manifest header".into(),
            ));
        }
        let job_bytes: [u8; JobId::WIRE_LEN] = r
            .read_bytes(JobId::WIRE_LEN)?
            .try_into()
            .expect("JobId::WIRE_LEN bytes");
        let job_id = JobId::from_le_bytes(job_bytes);
        let parts = SnapshotParts(r.read_u32()?);
        let family_id = r.read_u64()?;
        let sandbox_epoch = r.read_u64()?;

        let saved_clocks = SavedClocks {
            monotonic_ns: r.read_u64()?,
            realtime_ns: r.read_u64()?,
            boottime_ns: r.read_u64()?,
        };

        let parent_manifest = if (flags & MANIFEST_FLAG_INLINE_PARENT) != 0 {
            let has_parent = read_bool(&mut r, "has_parent_manifest")?;
            let raw: [u8; BlobId::WIRE_LEN] = r
                .read_bytes(BlobId::WIRE_LEN)?
                .try_into()
                .expect("BlobId::WIRE_LEN bytes");
            if has_parent {
                Some(BlobId::from_bytes(raw))
            } else {
                None
            }
        } else {
            resolve_opt_ref(&env.refs, r.read_u32()?, "parent_manifest")?
        };
        let memory_tree_root = resolve_opt_ref(&env.refs, r.read_u32()?, "memory_tree_root")?;

        let table_count = r.read_u32()? as usize;
        let mut table_entries = Vec::with_capacity(table_count.min(1024));
        for _ in 0..table_count {
            let table_name = r.read_str()?;
            let kind_id = r.read_u16()?;
            let schema_version = r.read_u32()?;
            let schema_digest = r.read_u64()?;
            let persist_mode = TablePersistMode::from_u8(r.read_u8()?)?;
            let image_blob = resolve_ref(&env.refs, r.read_u32()?, "table.image_blob")?;
            table_entries.push(TableImageRef {
                table_name,
                kind_id,
                schema_version,
                schema_digest,
                persist_mode,
                image_blob,
            });
        }

        let space_count = r.read_u32()? as usize;
        let mut memory_spaces = Vec::with_capacity(space_count.min(256));
        for _ in 0..space_count {
            let object_id = r.read_u64()?;
            let brk_start = r.read_u64()?;
            let brk_current = r.read_u64()?;
            let vma_count = r.read_u32()? as usize;
            let mut vmas = Vec::with_capacity(vma_count.min(1024));
            for _ in 0..vma_count {
                let start = r.read_u64()?;
                let len = r.read_u64()?;
                let prot = r.read_u8()?;
                let kind = r.read_u8()?;
                let vma_flags = r.read_u32()?;
                let has_file = read_bool(&mut r, "vma.has_file")?;
                let raw_fid = r.read_u64()?;
                let file_offset = r.read_u64()?;
                vmas.push(VmaSnapshotDesc {
                    start,
                    len,
                    prot,
                    kind,
                    flags: vma_flags,
                    file_object_id: has_file.then_some(raw_fid),
                    file_offset,
                });
            }
            memory_spaces.push(MemorySpaceDesc {
                object_id,
                brk_start,
                brk_current,
                vmas,
            });
        }

        let fc_count = r.read_u32()? as usize;
        let mut file_contents = Vec::with_capacity(fc_count.min(1024));
        for _ in 0..fc_count {
            let object_id = r.read_u64()?;
            let size = r.read_u64()?;
            file_contents.push(FileContentDesc { object_id, size });
        }

        let fs_count = r.read_u32()? as usize;
        let mut fs_roots = Vec::with_capacity(fs_count.min(256));
        for _ in 0..fs_count {
            let mount_path = r.read_str()?;
            let fs_kind = r.read_str()?;
            let root_blob = resolve_ref(&env.refs, r.read_u32()?, "fs_root.root_blob")?;
            let lease_epoch = r.read_u64()?;
            fs_roots.push(FsRootRef {
                mount_path,
                fs_kind,
                root_blob,
                lease_epoch,
            });
        }

        let gpu_meta = if read_bool(&mut r, "has_gpu_meta")? {
            let card_model = r.read_str()?;
            let driver_version = r.read_str()?;
            let slice_profile = r.read_str()?;
            let config_flags = r.read_u64()?;
            let driver_state_blob = resolve_ref(&env.refs, r.read_u32()?, "gpu.driver_state_blob")?;
            let gpu_memory_tree_root =
                resolve_opt_ref(&env.refs, r.read_u32()?, "gpu.gpu_memory_tree_root")?;
            Some(GpuSnapshotMeta {
                card_model,
                driver_version,
                slice_profile,
                config_flags,
                driver_state_blob,
                gpu_memory_tree_root,
            })
        } else {
            None
        };

        let transient_secrets = if read_bool(&mut r, "has_transient_secrets")? {
            let len = r.read_u32()? as usize;
            let bytes = r.read_bytes(len)?.to_vec();
            Some(bytes)
        } else {
            None
        };

        let has_fp_ext = (flags & MANIFEST_FLAG_HAS_FP_EXT) != 0;
        if has_fp_ext && (flags & MANIFEST_FLAG_HAS_LIVE_TASKS) == 0 {
            return Err(SnapshotError::InvalidManifest(
                "MANIFEST_FLAG_HAS_FP_EXT set without MANIFEST_FLAG_HAS_LIVE_TASKS".into(),
            ));
        }

        let live_tasks = if (flags & MANIFEST_FLAG_HAS_LIVE_TASKS) != 0 {
            if format_version < FIRST_VERSION_WITH_PROCESS_STATE {
                return Err(v1_live_tasks_refused());
            }
            let count = r.read_u32()? as usize;
            let mut tasks = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                tasks.push(decode_captured_task_state(&mut r, has_fp_ext)?);
            }
            tasks
        } else {
            Vec::new()
        };

        let guest_cpu = if (flags & MANIFEST_FLAG_HAS_GUEST_CPU) != 0 {
            let len = r.read_u32()? as usize;
            let bytes = r.read_bytes(len)?;
            Some(GuestCpuFeatures::decode_bytes(bytes)?)
        } else {
            None
        };

        let guestfs_state = if (flags & MANIFEST_FLAG_HAS_GUESTFS_STATE) != 0 {
            let len = r.read_u32()? as usize;
            let bytes = r.read_bytes(len)?.to_vec();
            Some(bytes)
        } else {
            None
        };

        let volume_mounts = if format_version > LAST_VERSION_WITHOUT_VOLUME_MOUNTS {
            let count = r.read_u32()? as usize;
            if count == 0 {
                return Err(SnapshotError::InvalidManifest(format!(
                    "manifest version {format_version} has empty volume_mounts section"
                )));
            }
            if count > r.remaining() / 17 {
                return Err(SnapshotError::InvalidManifest(format!(
                    "volume_mounts count {count} exceeds payload size"
                )));
            }
            let mut mounts = Vec::with_capacity(count);
            for _ in 0..count {
                let volume_id = r.read_u64()?;
                let mount_path = r.read_str()?;
                let read_only = read_bool(&mut r, "volume_mount.read_only")?;
                let state_blob =
                    resolve_opt_ref(&env.refs, r.read_u32()?, "volume_mount.state_blob")?;
                mounts.push(VolumeMountManifestEntry {
                    volume_id,
                    mount_path,
                    read_only,
                    state_blob,
                });
            }
            mounts
        } else {
            Vec::new()
        };

        if r.remaining() != 0 {
            return Err(SnapshotError::InvalidManifest(format!(
                "SnapshotManifest has {} trailing bytes",
                r.remaining()
            )));
        }

        let manifest = Self {
            format_version,
            schema_epoch,
            min_build,
            arch,
            job_id,
            parts,
            mode,
            durable,
            family_id,
            parent_manifest,
            sandbox_epoch,
            saved_clocks,
            table_entries,
            memory_tree_root,
            memory_spaces,
            file_contents,
            fs_roots,
            gpu_meta,
            transient_secrets,
            live_tasks,
            guest_cpu,
            guestfs_state,
            volume_mounts,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Encode directly into [`IndexEnvelope`] wire bytes.
    pub fn encode(&self) -> Result<Vec<u8>, SnapshotError> {
        Ok(self.to_envelope()?.encode()?)
    }

    /// Decode directly from [`IndexEnvelope`] wire bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let env = IndexEnvelope::decode(bytes)?;
        Self::from_envelope(&env)
    }

    /// Commit this manifest to `store` as an [`IndexKind::Manifest`] index blob.
    pub fn commit(&self, store: &dyn BlobStore) -> Result<(BlobId, BlobMeta), SnapshotError> {
        let env = self.to_envelope()?;
        Ok(store.put_index(&env)?)
    }

    /// Load, verify, and decode a [`SnapshotManifest`] from `store`.
    pub fn load(store: &dyn BlobStore, id: &BlobId) -> Result<Self, SnapshotError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }

    /// Look up a table image reference by `table_name`.
    pub fn table_entry(&self, table_name: &str) -> Option<&TableImageRef> {
        self.table_entries
            .iter()
            .find(|t| t.table_name == table_name)
    }

    /// Return the `root_blob` [`BlobId`] of the root (`/`) `RVIM` image entry, if present.
    pub fn rootfs_image_id(&self) -> Option<BlobId> {
        self.fs_roots
            .iter()
            .find(|r| r.mount_path == "/" && r.fs_kind == RVIM_FS_KIND)
            .map(|r| r.root_blob)
    }
}

// ===========================================================================
// TableImageIndex (`IndexKind::TableImageIndex`)
// ===========================================================================

/// Index blob describing one columnar table's `Full` base image slices plus
/// zero or more `DirtyDelta` layer slices (`IndexKind::TableImageIndex`).
///
/// Storing the base slices + delta slices directly inside a single
/// `TableImageIndex` guarantees that:
/// - Every data blob respects `blob_cap` via [`split_fixed`].
/// - Every referenced data [`BlobId`] lives in [`IndexEnvelope::refs`].
/// - Restoring a table NEVER reads any parent manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableImageIndex {
    pub table_name: String,
    pub kind_id: u16,
    pub schema_version: u32,
    pub schema_digest: u64,
    pub persist_mode: TablePersistMode,
    /// `Full` `RVTB0001` table image split across one or more data blobs.
    pub base_slices: Vec<BlobSlice>,
    /// Ordered `DirtyDelta` `RVTB0001` layers applied over `base_slices`.
    pub delta_layers: Vec<Vec<BlobSlice>>,
}

impl TableImageIndex {
    /// Store a full `RVTB0001` table image into `store` (cut via `split_fixed`
    /// at `blob_cap`) and return the persisted [`TableImageIndex`], its
    /// [`BlobId`], and `(data_bytes_written, index_bytes_written)`.
    #[allow(clippy::too_many_arguments)]
    pub fn store_full(
        store: &dyn BlobStore,
        blob_cap: usize,
        table_name: impl Into<String>,
        kind_id: u16,
        schema_version: u32,
        schema_digest: u64,
        full_bytes: &[u8],
    ) -> Result<(Self, BlobId, u64, u64), SnapshotError> {
        check_table_image_caps(full_bytes.len().div_ceil(blob_cap.max(1)), full_bytes.len())?;
        let base_slices = split_fixed(store, full_bytes, blob_cap)?;
        let data_bytes: u64 = base_slices.iter().map(|s| s.len as u64).sum();
        let idx = Self {
            table_name: table_name.into(),
            kind_id,
            schema_version,
            schema_digest,
            persist_mode: TablePersistMode::Full,
            base_slices,
            delta_layers: Vec::new(),
        };
        let (id, meta) = idx.store_to(store)?;
        Ok((idx, id, data_bytes, meta.size))
    }

    /// Append a `DirtyDelta` `RVTB0001` layer on top of an existing
    /// [`TableImageIndex`], writing only the new delta bytes + updated index
    /// blob while reusing all existing base/prior-delta data blobs untouched.
    pub fn append_delta(
        &self,
        store: &dyn BlobStore,
        blob_cap: usize,
        delta_bytes: &[u8],
    ) -> Result<(Self, BlobId, u64, u64), SnapshotError> {
        let (slices, bytes) = self.image_size();
        check_table_image_caps(
            slices.saturating_add(delta_bytes.len().div_ceil(blob_cap.max(1))),
            bytes.saturating_add(delta_bytes.len()),
        )?;
        let new_layer = split_fixed(store, delta_bytes, blob_cap)?;
        let data_bytes: u64 = new_layer.iter().map(|s| s.len as u64).sum();
        let mut next = self.clone();
        next.persist_mode = TablePersistMode::Delta;
        next.delta_layers.push(new_layer);
        let (id, meta) = next.store_to(store)?;
        Ok((next, id, data_bytes, meta.size))
    }

    /// Reassemble the `Full` base image bytes from `store`.
    pub fn load_base_bytes(&self, store: &dyn BlobStore) -> Result<Vec<u8>, SnapshotError> {
        read_blob_slices(store, &self.base_slices)
    }

    /// Reassemble every `DirtyDelta` layer's bytes in order from `store`.
    pub fn load_delta_layers(&self, store: &dyn BlobStore) -> Result<Vec<Vec<u8>>, SnapshotError> {
        let mut total_slices = self.base_slices.len();
        let mut total_bytes = checked_slices_byte_len(&self.base_slices)?;
        let mut out = Vec::with_capacity(self.delta_layers.len());
        for layer in &self.delta_layers {
            total_slices = total_slices.checked_add(layer.len()).ok_or_else(|| {
                SnapshotError::InvalidManifest("table delta slice count overflow".into())
            })?;
            if total_slices > MAX_TABLE_IMAGE_SLICES {
                return Err(SnapshotError::InvalidManifest(format!(
                    "table image total slice count {total_slices} exceeds cap {MAX_TABLE_IMAGE_SLICES}"
                )));
            }
            let layer_bytes = checked_slices_byte_len(layer)?;
            total_bytes = total_bytes.checked_add(layer_bytes).ok_or_else(|| {
                SnapshotError::InvalidManifest("table delta total byte length overflow".into())
            })?;
            if total_bytes > MAX_TABLE_IMAGE_BYTES {
                return Err(SnapshotError::InvalidManifest(format!(
                    "table image cumulative byte length {total_bytes} exceeds cap {MAX_TABLE_IMAGE_BYTES}"
                )));
            }
            out.push(read_blob_slices(store, layer)?);
        }
        Ok(out)
    }

    /// Encode this [`TableImageIndex`] into an [`IndexEnvelope`] of kind
    /// [`IndexKind::TableImageIndex`].
    pub fn to_envelope(&self) -> Result<IndexEnvelope, SnapshotError> {
        let (slices, bytes) = self.image_size();
        check_table_image_caps(slices, bytes)?;
        let mut refs = RefTable::new();
        let mut p = Vec::new();
        p.extend_from_slice(&TABLE_IMAGE_INDEX_MAGIC);
        p.extend_from_slice(&TABLE_IMAGE_INDEX_VERSION.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        write_str(&mut p, &self.table_name, "table_image_index.table_name")?;
        p.extend_from_slice(&self.kind_id.to_le_bytes());
        p.extend_from_slice(&self.schema_version.to_le_bytes());
        p.extend_from_slice(&self.schema_digest.to_le_bytes());
        p.push(self.persist_mode as u8);

        encode_slice_list(&mut p, &mut refs, &self.base_slices)?;
        write_len_u32(&mut p, self.delta_layers.len(), "delta_layers")?;
        for layer in &self.delta_layers {
            encode_slice_list(&mut p, &mut refs, layer)?;
        }

        Ok(IndexEnvelope::new(
            IndexKind::TableImageIndex,
            refs.into_vec(),
            p,
        ))
    }

    /// Decode a [`TableImageIndex`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, SnapshotError> {
        if env.kind != IndexKind::TableImageIndex {
            return Err(SnapshotError::InvalidManifest(format!(
                "expected IndexKind::TableImageIndex, got {:?}",
                env.kind
            )));
        }
        let mut r = PayloadReader::new(&env.payload);
        let magic = r.read_bytes(4)?;
        if magic != TABLE_IMAGE_INDEX_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid TableImageIndex magic".into(),
            ));
        }
        let version = r.read_u16()?;
        if version != TABLE_IMAGE_INDEX_VERSION {
            return Err(SnapshotError::InvalidManifest(format!(
                "unsupported TableImageIndex version {version}"
            )));
        }
        let flags = r.read_u16()?;
        if flags != 0 {
            return Err(SnapshotError::InvalidManifest(format!(
                "non-zero TableImageIndex flags {flags:#x}"
            )));
        }
        let table_name = r.read_str()?;
        let kind_id = r.read_u16()?;
        let schema_version = r.read_u32()?;
        let schema_digest = r.read_u64()?;
        let persist_mode = TablePersistMode::from_u8(r.read_u8()?)?;

        let base_slices = decode_slice_list(&mut r, &env.refs)?;
        let delta_count = r.read_u32()? as usize;
        if delta_count > r.remaining() / 4 {
            return Err(SnapshotError::InvalidManifest(
                "delta_layer count exceeds remaining payload bytes".into(),
            ));
        }
        let mut total_slices = base_slices.len();
        let mut delta_layers = Vec::with_capacity(delta_count.min(256));
        for _ in 0..delta_count {
            let layer = decode_slice_list(&mut r, &env.refs)?;
            total_slices = total_slices.checked_add(layer.len()).ok_or_else(|| {
                SnapshotError::InvalidManifest("TableImageIndex slice count overflow".into())
            })?;
            if total_slices > MAX_TABLE_IMAGE_SLICES {
                return Err(SnapshotError::InvalidManifest(format!(
                    "TableImageIndex total slice count {total_slices} exceeds cap {MAX_TABLE_IMAGE_SLICES}"
                )));
            }
            delta_layers.push(layer);
        }

        if r.remaining() != 0 {
            return Err(SnapshotError::InvalidManifest(format!(
                "TableImageIndex has {} trailing bytes",
                r.remaining()
            )));
        }

        Ok(Self {
            table_name,
            kind_id,
            schema_version,
            schema_digest,
            persist_mode,
            base_slices,
            delta_layers,
        })
    }

    /// Persist this [`TableImageIndex`] into `store`.
    pub fn store_to(&self, store: &dyn BlobStore) -> Result<(BlobId, BlobMeta), SnapshotError> {
        let env = self.to_envelope()?;
        Ok(store.put_index(&env)?)
    }

    /// Load, verify, and decode a [`TableImageIndex`] from `store`.
    pub fn load_from(store: &dyn BlobStore, id: &BlobId) -> Result<Self, SnapshotError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

impl TableImageIndex {
    /// `(slice count, byte length)` summed over the base image and every delta layer.
    fn image_size(&self) -> (usize, usize) {
        std::iter::once(&self.base_slices)
            .chain(&self.delta_layers)
            .flatten()
            .fold((0usize, 0usize), |(n, b), s| {
                (n + 1, b.saturating_add(s.len as usize))
            })
    }
}

/// Reject at write time any table image that restore would refuse to read back.
fn check_table_image_caps(slices: usize, bytes: usize) -> Result<(), SnapshotError> {
    if slices > MAX_TABLE_IMAGE_SLICES {
        return Err(SnapshotError::InvalidManifest(format!(
            "table image slice count {slices} exceeds cap {MAX_TABLE_IMAGE_SLICES}"
        )));
    }
    if bytes > MAX_TABLE_IMAGE_BYTES {
        return Err(SnapshotError::InvalidManifest(format!(
            "table image byte length {bytes} exceeds cap {MAX_TABLE_IMAGE_BYTES}"
        )));
    }
    Ok(())
}

fn checked_slices_byte_len(slices: &[BlobSlice]) -> Result<usize, SnapshotError> {
    if slices.len() > MAX_TABLE_IMAGE_SLICES {
        return Err(SnapshotError::InvalidManifest(format!(
            "table image slice count {} exceeds cap {MAX_TABLE_IMAGE_SLICES}",
            slices.len()
        )));
    }
    let mut total: usize = 0;
    for s in slices {
        if s.offset.checked_add(s.len).is_none() {
            return Err(SnapshotError::InvalidManifest(
                "table image slice offset + len overflows u32".into(),
            ));
        }
        let len = usize::try_from(s.len).map_err(|_| {
            SnapshotError::InvalidManifest("table image slice length exceeds usize".into())
        })?;
        total = total.checked_add(len).ok_or_else(|| {
            SnapshotError::InvalidManifest("table image total byte length overflow".into())
        })?;
        if total > MAX_TABLE_IMAGE_BYTES {
            return Err(SnapshotError::InvalidManifest(format!(
                "table image byte length {total} exceeds cap {MAX_TABLE_IMAGE_BYTES}"
            )));
        }
    }
    Ok(total)
}

fn read_blob_slices(store: &dyn BlobStore, slices: &[BlobSlice]) -> Result<Vec<u8>, SnapshotError> {
    let total = checked_slices_byte_len(slices)?;
    let mut out = Vec::with_capacity(total.min(64 * 1024));
    for s in slices {
        let expected_len = s.len as usize;
        let chunk = store.get_range(&s.blob_id, s.offset as u64, expected_len)?;
        if chunk.len() != expected_len {
            return Err(SnapshotError::InvalidManifest(format!(
                "table image slice short read: expected {expected_len} bytes, got {}",
                chunk.len()
            )));
        }
        if out
            .len()
            .checked_add(chunk.len())
            .is_none_or(|n| n > MAX_TABLE_IMAGE_BYTES)
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "table image assembled byte length exceeds cap {MAX_TABLE_IMAGE_BYTES}"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn encode_slice_list(
    out: &mut Vec<u8>,
    refs: &mut RefTable,
    slices: &[BlobSlice],
) -> Result<(), SnapshotError> {
    write_len_u32(out, slices.len(), "blob_slices")?;
    for s in slices {
        let ref_idx = refs.intern(s.blob_id)?;
        out.extend_from_slice(&ref_idx.to_le_bytes());
        out.extend_from_slice(&s.offset.to_le_bytes());
        out.extend_from_slice(&s.len.to_le_bytes());
    }
    Ok(())
}

fn decode_slice_list(
    r: &mut PayloadReader<'_>,
    refs: &[BlobId],
) -> Result<Vec<BlobSlice>, SnapshotError> {
    let count = r.read_u32()? as usize;
    if count > MAX_TABLE_IMAGE_SLICES {
        return Err(SnapshotError::InvalidManifest(format!(
            "blob_slice count {count} exceeds cap {MAX_TABLE_IMAGE_SLICES}"
        )));
    }
    if count > r.remaining() / 12 {
        return Err(SnapshotError::InvalidManifest(
            "blob_slice count exceeds remaining payload bytes".into(),
        ));
    }
    let mut slices = Vec::with_capacity(count);
    for _ in 0..count {
        let ref_idx = r.read_u32()?;
        let blob_id = resolve_ref(refs, ref_idx, "blob_slice.blob_id")?;
        let offset = r.read_u32()?;
        let len = r.read_u32()?;
        if offset.checked_add(len).is_none() {
            return Err(SnapshotError::InvalidManifest(
                "blob_slice offset + len overflows u32".into(),
            ));
        }
        slices.push(BlobSlice {
            blob_id,
            offset,
            len,
        });
    }
    Ok(slices)
}

// ===========================================================================
// Envelope ref-table & payload codec helpers
// ===========================================================================

struct RefTable {
    refs: Vec<BlobId>,
    index: HashMap<BlobId, u32>,
}

impl RefTable {
    fn new() -> Self {
        Self {
            refs: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn intern(&mut self, id: BlobId) -> Result<u32, SnapshotError> {
        if id.is_zero() {
            return Err(SnapshotError::InvalidManifest(
                "manifest cannot reference zero BlobId".into(),
            ));
        }
        if let Some(&idx) = self.index.get(&id) {
            return Ok(idx);
        }
        let idx = u32::try_from(self.refs.len()).map_err(|_| {
            SnapshotError::InvalidManifest("manifest ref_count exceeds u32::MAX - 1".into())
        })?;
        if idx == NO_REF {
            return Err(SnapshotError::InvalidManifest(
                "manifest ref_count reached reserved NO_REF sentinel".into(),
            ));
        }
        self.refs.push(id);
        self.index.insert(id, idx);
        Ok(idx)
    }

    fn intern_opt(&mut self, id: Option<BlobId>) -> Result<u32, SnapshotError> {
        match id {
            Some(b) => self.intern(b),
            None => Ok(NO_REF),
        }
    }

    fn into_vec(self) -> Vec<BlobId> {
        self.refs
    }
}

fn resolve_ref(refs: &[BlobId], idx: u32, field: &'static str) -> Result<BlobId, SnapshotError> {
    refs.get(idx as usize).copied().ok_or_else(|| {
        SnapshotError::InvalidManifest(format!(
            "{field} ref_index {idx} out of bounds (refs.len() == {})",
            refs.len()
        ))
    })
}

fn resolve_opt_ref(
    refs: &[BlobId],
    idx: u32,
    field: &'static str,
) -> Result<Option<BlobId>, SnapshotError> {
    if idx == NO_REF {
        Ok(None)
    } else {
        resolve_ref(refs, idx, field).map(Some)
    }
}

fn write_len_u32(out: &mut Vec<u8>, len: usize, field: &'static str) -> Result<(), SnapshotError> {
    let n = u32::try_from(len)
        .map_err(|_| SnapshotError::InvalidManifest(format!("{field} length exceeds u32")))?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn write_str(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), SnapshotError> {
    write_len_u32(out, s.len(), field)?;
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

struct PayloadReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PayloadReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SnapshotError::InvalidManifest("payload cursor overflow".into()))?;
        if end > self.buf.len() {
            return Err(SnapshotError::InvalidManifest(
                "unexpected EOF decoding manifest payload".into(),
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_str(&mut self) -> Result<String, SnapshotError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| SnapshotError::InvalidManifest("invalid UTF-8 string in manifest".into()))
    }
}

fn read_bool(r: &mut PayloadReader<'_>, field: &'static str) -> Result<bool, SnapshotError> {
    match r.read_u8()? {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(SnapshotError::InvalidManifest(format!(
            "invalid bool byte {other} for {field}"
        ))),
    }
}

fn encode_captured_task_state(out: &mut Vec<u8>, task: &CapturedTaskState, include_fp_ext: bool) {
    out.extend_from_slice(&task.tid.to_le_bytes());
    out.extend_from_slice(&task.tgid.to_le_bytes());
    out.extend_from_slice(&task.address_space_object_id.to_le_bytes());

    for &x in &task.general_regs.x {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&task.general_regs.sp.to_le_bytes());
    out.extend_from_slice(&task.general_regs.pc.to_le_bytes());
    out.extend_from_slice(&task.general_regs.pstate.to_le_bytes());
    out.extend_from_slice(&task.general_regs.tpidr_el0.to_le_bytes());
    out.extend_from_slice(&task.general_regs.orig_x0.to_le_bytes());

    for pair in &task.fp_state.vregs {
        out.extend_from_slice(&pair[0].to_le_bytes());
        out.extend_from_slice(&pair[1].to_le_bytes());
    }
    out.extend_from_slice(&task.fp_state.fpsr.to_le_bytes());
    out.extend_from_slice(&task.fp_state.fpcr.to_le_bytes());
    out.extend_from_slice(&task.fp_state.reserved[0].to_le_bytes());
    out.extend_from_slice(&task.fp_state.reserved[1].to_le_bytes());

    let rec = &task.restart_record;
    out.extend_from_slice(&rec.pinned_fd0.index.to_le_bytes());
    out.extend_from_slice(&rec.pinned_fd0.generation.to_le_bytes());
    out.extend_from_slice(&rec.pinned_fd1.index.to_le_bytes());
    out.extend_from_slice(&rec.pinned_fd1.generation.to_le_bytes());
    out.extend_from_slice(&rec.pinned_wait_queue.index.to_le_bytes());
    out.extend_from_slice(&rec.pinned_wait_queue.generation.to_le_bytes());
    out.extend_from_slice(&rec.pinned_aux.to_le_bytes());
    out.extend_from_slice(&rec.bytes_transferred.to_le_bytes());
    out.extend_from_slice(&rec.deadline_nanos.to_le_bytes());
    out.extend_from_slice(&rec.syscall_nr.to_le_bytes());
    out.extend_from_slice(&rec.saved_sigmask.to_le_bytes());
    for &arg in &rec.args {
        out.extend_from_slice(&arg.to_le_bytes());
    }
    out.extend_from_slice(&rec.clock_id.to_le_bytes());
    out.extend_from_slice(&rec.flags.to_le_bytes());
    out.extend_from_slice(&rec.restart_kind.to_le_bytes());
    out.extend_from_slice(&rec.phase.to_le_bytes());

    let st = &task.private_state;
    out.extend_from_slice(&st.clear_child_tid.to_le_bytes());
    out.extend_from_slice(&st.set_child_tid.to_le_bytes());
    out.extend_from_slice(&st.robust_list_head.to_le_bytes());
    out.extend_from_slice(&st.robust_list_len.to_le_bytes());
    out.extend_from_slice(&st.sigaltstack_sp.to_le_bytes());
    out.extend_from_slice(&st.sigaltstack_size.to_le_bytes());
    out.extend_from_slice(&st.blocked_mask.to_le_bytes());
    out.extend_from_slice(&st.saved_sigmask.to_le_bytes());
    out.extend_from_slice(&st.sigaltstack_flags.to_le_bytes());
    out.extend_from_slice(&st.has_saved_sigmask.to_le_bytes());

    let ps = &task.process;
    out.extend_from_slice(&(ps.actions.len() as u32).to_le_bytes());
    for (signo, act) in &ps.actions {
        out.extend_from_slice(&signo.to_le_bytes());
        out.extend_from_slice(&act.handler.to_le_bytes());
        out.extend_from_slice(&act.flags.to_le_bytes());
        out.extend_from_slice(&act.restorer.to_le_bytes());
        out.extend_from_slice(&act.mask.to_le_bytes());
    }
    for queue in [&ps.task_pending, &ps.group_pending] {
        out.extend_from_slice(&(queue.len() as u32).to_le_bytes());
        for info in queue {
            out.extend_from_slice(&info.signo.to_le_bytes());
            out.extend_from_slice(&info.errno.to_le_bytes());
            out.extend_from_slice(&info.code.to_le_bytes());
            out.extend_from_slice(&info.fields);
        }
    }
    for limit in &ps.limits {
        out.extend_from_slice(&limit.cur.to_le_bytes());
        out.extend_from_slice(&limit.max.to_le_bytes());
    }
    out.extend_from_slice(&ps.dumpable.to_le_bytes());
    out.extend_from_slice(&ps.comm);
    out.extend_from_slice(&ps.pdeathsig.to_le_bytes());
    out.push(u8::from(ps.child_subreaper));
    out.extend_from_slice(&ps.next_tid.to_le_bytes());

    if include_fp_ext {
        match &task.fp_ext {
            None => out.push(0u8),
            Some(ext) => {
                out.push(1u8);
                out.extend_from_slice(&ext.feature_mask.to_le_bytes());
                out.extend_from_slice(&(ext.tail.len() as u32).to_le_bytes());
                out.extend_from_slice(&ext.tail);
            }
        }
    }
}

fn v1_live_tasks_refused() -> SnapshotError {
    SnapshotError::InvalidManifest(
        "SnapshotManifest version 1 does not carry the signal state of its live tasks; \
         take a new snapshot"
            .into(),
    )
}

fn read_i32(r: &mut PayloadReader<'_>) -> Result<i32, SnapshotError> {
    Ok(r.read_u32()? as i32)
}

fn decode_pending_queue(r: &mut PayloadReader<'_>) -> Result<Vec<QueuedSigInfo>, SnapshotError> {
    let count = r.read_u32()? as usize;
    let mut queue = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        queue.push(QueuedSigInfo {
            signo: read_i32(r)?,
            errno: read_i32(r)?,
            code: read_i32(r)?,
            _pad: 0,
            fields: r.read_bytes(112)?.try_into().expect("112 bytes"),
        });
    }
    Ok(queue)
}

fn decode_process_state(r: &mut PayloadReader<'_>) -> Result<ProcessSnapshotState, SnapshotError> {
    let action_count = r.read_u32()? as usize;
    let mut actions = Vec::with_capacity(action_count.min(64));
    for _ in 0..action_count {
        let signo = read_i32(r)?;
        actions.push((
            signo,
            PlainSigAction {
                handler: r.read_u64()?,
                flags: r.read_u64()?,
                restorer: r.read_u64()?,
                mask: r.read_u64()?,
            },
        ));
    }
    let task_pending = decode_pending_queue(r)?;
    let group_pending = decode_pending_queue(r)?;
    let mut limits = [RLimit::default(); RLIM_NLIMITS];
    for limit in &mut limits {
        limit.cur = r.read_u64()?;
        limit.max = r.read_u64()?;
    }
    Ok(ProcessSnapshotState {
        actions,
        task_pending,
        group_pending,
        limits,
        dumpable: r.read_u32()?,
        comm: r
            .read_bytes(TASK_COMM_LEN)?
            .try_into()
            .expect("TASK_COMM_LEN bytes"),
        pdeathsig: read_i32(r)?,
        child_subreaper: read_bool(r, "child_subreaper")?,
        next_tid: r.read_u32()?,
    })
}

fn decode_captured_task_state(
    r: &mut PayloadReader<'_>,
    include_fp_ext: bool,
) -> Result<CapturedTaskState, SnapshotError> {
    let tid = r.read_u32()?;
    let tgid = r.read_u32()?;
    let address_space_object_id = r.read_u64()?;

    let mut x = [0u64; 31];
    for slot in &mut x {
        *slot = r.read_u64()?;
    }
    let general_regs = TaskGeneralRegs {
        x,
        sp: r.read_u64()?,
        pc: r.read_u64()?,
        pstate: r.read_u64()?,
        tpidr_el0: r.read_u64()?,
        orig_x0: r.read_u64()?,
    };

    let mut vregs = [[0u64; 2]; 32];
    for pair in &mut vregs {
        pair[0] = r.read_u64()?;
        pair[1] = r.read_u64()?;
    }
    let fp_state = TaskFpState {
        vregs,
        fpsr: r.read_u32()?,
        fpcr: r.read_u32()?,
        reserved: [r.read_u32()?, r.read_u32()?],
    };

    let pinned_fd0 = Handle::from_raw_parts(r.read_u32()?, r.read_u32()?);
    let pinned_fd1 = Handle::from_raw_parts(r.read_u32()?, r.read_u32()?);
    let pinned_wait_queue = Handle::from_raw_parts(r.read_u32()?, r.read_u32()?);
    let pinned_aux = r.read_u64()?;
    let bytes_transferred = r.read_u64()?;
    let deadline_nanos = r.read_u64()?;
    let syscall_nr = r.read_u64()?;
    let saved_sigmask = r.read_u64()?;
    let mut args = [0u64; 6];
    for a in &mut args {
        *a = r.read_u64()?;
    }
    let restart_record = RestartRecord {
        pinned_fd0,
        pinned_fd1,
        pinned_wait_queue,
        pinned_aux,
        bytes_transferred,
        deadline_nanos,
        syscall_nr,
        saved_sigmask,
        args,
        clock_id: r.read_u32()?,
        flags: r.read_u32()?,
        restart_kind: r.read_u32()?,
        phase: r.read_u32()?,
    };

    let mut private_state = TaskPrivateState::initial();
    private_state.clear_child_tid = r.read_u64()?;
    private_state.set_child_tid = r.read_u64()?;
    private_state.robust_list_head = r.read_u64()?;
    private_state.robust_list_len = r.read_u64()?;
    private_state.sigaltstack_sp = r.read_u64()?;
    private_state.sigaltstack_size = r.read_u64()?;
    private_state.blocked_mask = r.read_u64()?;
    private_state.saved_sigmask = r.read_u64()?;
    private_state.sigaltstack_flags = r.read_u32()?;
    private_state.has_saved_sigmask = r.read_u32()?;

    let process = decode_process_state(r)?;
    let fp_ext = if include_fp_ext {
        if read_bool(r, "captured_task.has_fp_ext")? {
            let feature_mask = r.read_u64()?;
            if feature_mask == 0 {
                return Err(SnapshotError::InvalidManifest(
                    "CapturedTaskState fp_ext feature_mask must be non-zero when present".into(),
                ));
            }
            let tail_len = r.read_u32()? as usize;
            if tail_len < MIN_FP_EXT_TAIL_BYTES {
                return Err(SnapshotError::InvalidManifest(format!(
                    "CapturedTaskState fp_ext tail length {tail_len} is smaller than the {MIN_FP_EXT_TAIL_BYTES}-byte XSAVE header"
                )));
            }
            if tail_len > MAX_FP_EXT_TAIL_BYTES {
                return Err(SnapshotError::InvalidManifest(format!(
                    "CapturedTaskState fp_ext tail length {tail_len} exceeds max {MAX_FP_EXT_TAIL_BYTES}"
                )));
            }
            let tail = r.read_bytes(tail_len)?.to_vec();
            Some(FpExtState { feature_mask, tail })
        } else {
            None
        }
    } else {
        None
    };

    Ok(CapturedTaskState {
        tid,
        tgid,
        address_space_object_id,
        general_regs,
        fp_state,
        fp_ext,
        restart_record,
        private_state,
        process,
    })
}

fn validate_volume_mount_path(path: &str) -> Result<(), SnapshotError> {
    if !path.starts_with('/')
        || path.ends_with('/')
        || path.as_bytes().contains(&0)
        || path[1..]
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(SnapshotError::InvalidManifest(format!(
            "volume mount path {path:?} must be absolute and normalised"
        )));
    }
    Ok(())
}
