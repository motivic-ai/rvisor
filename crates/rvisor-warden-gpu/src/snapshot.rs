//! GPU snapshot, live resume, and clone/restore orchestrator.
//!
//! Implements the safe seven-step GPU snapshot sequence:
//! 1. **Complete CUDA process discovery**: scans ALL tasks' FD tables (not just
//!    thread-group leaders) so non-leader threads holding GPU FDs are never missed.
//! 2. **Two-phase Lock All with timeout**: locks every CUDA process while threads
//!    remain runnable and the proxy gate is STILL OPEN so in-flight GPU work and
//!    stream callbacks drain cleanly. On failure/timeout, unlocks already-locked
//!    processes and returns a clean error without harming the sandbox.
//! 3. **Arm Proxy Gate & Pre-Checkpoint Refusal**: arms the proxy gate AFTER all
//!    locks return and inspects the RM object tree, MIG assignments, and open
//!    descriptors. Any non-checkpointable state (UVM, graphics/video, MIG, IMEX,
//!    shareable export, multicast, non-savable FD) unlocks all, opens the gate,
//!    and refuses BEFORE any `checkpoint()` call so the sandbox stays healthy.
//! 4. **Table-Persisted Memory Headroom (or Custom-Storage Streaming)**: raises
//!    the sandbox's memory limit by exact tracked GPU VRAM in use (recorded in
//!    [`GpuSnapshotState`] so clones inherit headroom and drop it at their own
//!    unlock), with optional bounded spill-to-disk window or zero-copy
//!    [`CustomStorageSink`] streaming.
//! 5. **Pause Non-CUDA Processes & Checkpoint CUDA Processes**: pauses every
//!    non-CUDA process while CUDA threads stay runnable; checkpoints sequentially
//!    when job-file IPC mode is active; parks threads faulting on released device
//!    mappings (`SigsegvLock`) with a watchdog that IMMEDIATELY aborts if the
//!    faulting TID is a CUDA restore thread TID.
//! 6. **Stop-the-World & Serialize**: drains in-flight host ioctls (respecting
//!    urgent lease-deadline fencing), stops all tasks, copies driver-pinned guest
//!    extents, and serializes [`GpuSnapshotImage`].
//! 7. **Resume Source & Clone/Restore**: validates exact card model, PCI IDs, and
//!    driver version; computes UUID [`DeviceRemapping`]; inherits headroom &
//!    parked tasks; restores -> unlocks -> drops headroom -> unparks ->
//!    resumes -> opens gate. On failure the world stays stopped and the gate
//!    stays closed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use rvisor_kernel_core::{ExtentRun, GuestRange, RegionId};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};

use crate::nvidia::{AssignedGpu, GpuUuid, NvidiaError, NvidiaProxy};
use crate::object_tree::{
    NonCheckpointableReason, RmClientHandle, RmObjectHandle, RmObjectKind, RmObjectSnapshotEntry,
    RmObjectTree, RmObjectTreeSnapshot,
};
use crate::passthrough::{BrokerFdId, BrokerTransport, GuestFd, PassthroughError};
use crate::pinned::{
    AddressSpaceId, ExtentMemoryOps, PinId, PinnedError, PinnedExtentTracker, PinnedSnapshotRecord,
};

/// Magic header for serialized [`GpuSnapshotImage`] binaries.
pub const GPU_SNAPSHOT_MAGIC: [u8; 4] = *b"RVGS";
/// Current binary format version for [`GpuSnapshotImage`].
pub const GPU_SNAPSHOT_VERSION: u16 = 1;

// ---------------------------------------------------------------------------
// Snapshot & Restore Data Model
// ---------------------------------------------------------------------------

/// Task descriptor inspected during complete CUDA process discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskInfo {
    pub tid: u32,
    pub tgid: u32,
    pub is_leader: bool,
    /// Open guest passthrough FDs visible in this specific task's FD table.
    pub open_device_fds: Vec<GuestFd>,
}

/// Fault delivered to `SigsegvLock` when a guest thread touches a mapping
/// released by CUDA checkpoint.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DeviceMappingFault {
    pub tgid: u32,
    pub tid: u32,
    pub fault_addr: u64,
}

/// Where GPU checkpoint memory is stored between checkpoint and unlock.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CheckpointStorageMode {
    /// Default CUDA checkpoint API: copies VRAM into guest anonymous RAM
    /// covered by sandbox-level headroom (with optional spill-to-disk window).
    GuestRam = 0,
    /// R615+ / CUDA 13.4+ custom-storage API: streams GPU memory directly into
    /// warden-managed extents via [`CustomStorageSink`], bypassing guest RAM.
    CustomStorage = 1,
}

/// First-class manifest reference to a GPU checkpoint extent stored via [`CustomStorageSink`].
///
/// Stored in the snapshot's explicit extent reference list (never hidden inside
/// opaque driver bytes) so garbage collection tracks reachability directly.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct GpuExtentRef {
    pub blob_id: BlobId,
    pub extent: ExtentRun,
    pub gpu_uuid: GpuUuid,
    pub tgid: u32,
    pub byte_len: u64,
}

/// Exact GPU hardware identity recorded in a snapshot and enforced on restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuHardwareSpec {
    pub model_name: String,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub driver_version: String,
    pub slice_profile: Option<String>,
    /// Source GPU UUIDs ordered by virtual GPU index `0..N`.
    pub gpu_uuids: Vec<GpuUuid>,
}

impl GpuHardwareSpec {
    /// Build a hardware spec from an active [`NvidiaProxy`]'s assigned GPUs.
    pub fn from_assigned(gpus: &[AssignedGpu]) -> Result<Self, SnapshotError> {
        let first = gpus.first().ok_or(SnapshotError::NoAssignedGpus)?;
        for (idx, gpu) in gpus.iter().enumerate() {
            if gpu.pci_vendor_id == 0 || gpu.pci_device_id == 0 {
                return Err(SnapshotError::HardwareMismatch {
                    reason: format!(
                        "GPU {idx} PCI ID {:04x}:{:04x} is unknown (0); cannot snapshot without a known PCI ID",
                        gpu.pci_vendor_id, gpu.pci_device_id
                    ),
                });
            }
            if (gpu.pci_vendor_id, gpu.pci_device_id) != (first.pci_vendor_id, first.pci_device_id)
                || gpu.driver_version != first.driver_version
                || gpu.mig_slice.as_ref().map(|m| &m.slice_profile)
                    != first.mig_slice.as_ref().map(|m| &m.slice_profile)
            {
                return Err(SnapshotError::HardwareMismatch {
                    reason: format!(
                        "GPU {idx} differs from GPU 0 in PCI ID, driver version or slice profile; cannot snapshot a mixed set"
                    ),
                });
            }
        }
        Ok(Self {
            model_name: first.model_name.clone(),
            pci_vendor_id: first.pci_vendor_id,
            pci_device_id: first.pci_device_id,
            driver_version: first.driver_version.clone(),
            slice_profile: first.mig_slice.as_ref().map(|m| m.slice_profile.clone()),
            gpu_uuids: gpus.iter().map(AssignedGpu::visible_uuid).collect(),
        })
    }
}

/// Mapping from source GPU UUIDs (`old_uuid`) to target GPU UUIDs (`new_uuid`)
/// applied during CUDA restore onto a different GPU of the exact same model.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeviceRemapping {
    pub uuid_map: BTreeMap<GpuUuid, GpuUuid>,
}

impl DeviceRemapping {
    /// Identity remapping (used when resuming the source sandbox in place).
    pub fn identity(uuids: &[GpuUuid]) -> Self {
        let mut uuid_map = BTreeMap::new();
        for &u in uuids {
            uuid_map.insert(u, u);
        }
        Self { uuid_map }
    }

    /// Validate exact hardware + PCI ID + driver version match and compute
    /// `old_uuid -> new_uuid` remapping for each virtual GPU `0..N`.
    pub fn compute(
        source: &GpuHardwareSpec,
        target_gpus: &[AssignedGpu],
    ) -> Result<Self, SnapshotError> {
        if source.gpu_uuids.len() != target_gpus.len() {
            return Err(SnapshotError::HardwareMismatch {
                reason: format!(
                    "GPU count mismatch: snapshot has {}, target has {}",
                    source.gpu_uuids.len(),
                    target_gpus.len()
                ),
            });
        }
        if source.pci_vendor_id == 0 || source.pci_device_id == 0 {
            return Err(SnapshotError::HardwareMismatch {
                reason: format!(
                    "snapshot PCI ID {:04x}:{:04x} is unknown (0)",
                    source.pci_vendor_id, source.pci_device_id
                ),
            });
        }

        let mut uuid_map = BTreeMap::new();
        for (idx, (&old_uuid, target)) in source.gpu_uuids.iter().zip(target_gpus).enumerate() {
            if target.pci_vendor_id != source.pci_vendor_id
                || target.pci_device_id != source.pci_device_id
            {
                return Err(SnapshotError::HardwareMismatch {
                    reason: format!(
                        "GPU {idx} PCI ID mismatch: snapshot {:04x}:{:04x}, target {:04x}:{:04x}",
                        source.pci_vendor_id,
                        source.pci_device_id,
                        target.pci_vendor_id,
                        target.pci_device_id
                    ),
                });
            }
            if target.driver_version != source.driver_version {
                return Err(SnapshotError::HardwareMismatch {
                    reason: format!(
                        "GPU {idx} driver version mismatch: snapshot `{}`, target `{}`",
                        source.driver_version, target.driver_version
                    ),
                });
            }
            let target_profile = target.mig_slice.as_ref().map(|m| m.slice_profile.as_str());
            if target_profile != source.slice_profile.as_deref() {
                return Err(SnapshotError::HardwareMismatch {
                    reason: format!(
                        "GPU {idx} slice profile mismatch: snapshot {:?}, target {:?}",
                        source.slice_profile, target_profile
                    ),
                });
            }
            uuid_map.insert(old_uuid, target.visible_uuid());
        }

        Ok(Self { uuid_map })
    }

    /// Translate a source GPU UUID to its target GPU UUID.
    pub fn map_uuid(&self, old: GpuUuid) -> Option<GpuUuid> {
        self.uuid_map.get(&old).copied()
    }
}

/// Checkpoint payload produced for one CUDA process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckpointArtifact {
    pub tgid: u32,
    /// Opaque driver checkpoint metadata / state bytes.
    pub opaque_driver_bytes: Vec<u8>,
    /// Amount of guest anonymous RAM charged for this process's checkpoint copy.
    pub guest_ram_bytes: u64,
    /// First-class GPU extent references when using [`CheckpointStorageMode::CustomStorage`].
    pub custom_extents: Vec<GpuExtentRef>,
}

/// Per-process record stored in [`GpuSnapshotImage`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckpointedProcess {
    pub tgid: u32,
    pub restore_thread_tid: Option<u32>,
    pub artifact: CheckpointArtifact,
}

/// Table-persisted GPU snapshot state inherited by clones and resumes.
///
/// Storing `headroom_bytes` and `parked_tasks` here guarantees that a clone
/// inherits the memory headroom required for its copied GPU state and drops
/// that headroom cleanly only at its own `unlock`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuSnapshotState {
    pub headroom_bytes: u64,
    pub tracked_vram_bytes: u64,
    pub guest_ram_checkpoint_bytes: u64,
    pub spilled_bytes: u64,
    pub spill_window_bytes: Option<u64>,
    pub storage_mode: CheckpointStorageMode,
    pub gate_armed: bool,
    pub parked_tasks: Vec<u32>,
    pub object_tree: RmObjectTreeSnapshot,
}

/// Complete serializable GPU snapshot image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuSnapshotImage {
    pub hardware: GpuHardwareSpec,
    pub state: GpuSnapshotState,
    pub cuda_processes: Vec<CheckpointedProcess>,
    pub pinned_extents: Vec<PinnedSnapshotRecord>,
    /// Aggregated first-class custom-storage GPU extent references for manifest GC.
    pub custom_storage_extents: Vec<GpuExtentRef>,
}

/// Configuration for [`GpuSnapshotOrchestrator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotConfig {
    pub lock_timeout: Duration,
    pub ioctl_drain_timeout: Duration,
    pub storage_mode: CheckpointStorageMode,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            lock_timeout: Duration::from_secs(10),
            ioctl_drain_timeout: Duration::from_secs(5),
            storage_mode: CheckpointStorageMode::GuestRam,
        }
    }
}

/// Outcome summary returned by [`GpuSnapshotOrchestrator::restore_from_snapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreReport {
    pub remapping: DeviceRemapping,
    pub restored_tgids: Vec<u32>,
    pub inherited_headroom_bytes: u64,
    pub dropped_headroom_bytes: u64,
    pub unparked_tasks: Vec<u32>,
    pub restored_pinned_extents: usize,
}

/// Errors returned by [`CudaCheckpointDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CudaDriverError {
    /// Lock timed out while waiting for in-flight GPU work to drain.
    LockTimeout { tgid: u32 },
    /// Lock failed for another driver reason.
    LockFailed { tgid: u32, reason: String },
    /// Process was not in the expected checkpoint state.
    InvalidState { tgid: u32, expected: &'static str },
    /// Out of memory allocating checkpoint buffer in guest RAM.
    OutOfMemory {
        tgid: u32,
        requested: u64,
        available: u64,
    },
    /// Checkpoint or restore operation failed.
    OperationFailed { tgid: u32, reason: String },
    /// Custom storage sink failed.
    StorageError(String),
}

impl fmt::Display for CudaDriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockTimeout { tgid } => {
                write!(f, "CUDA process {tgid} lock timed out")
            }
            Self::LockFailed { tgid, reason } => {
                write!(f, "CUDA process {tgid} lock failed: {reason}")
            }
            Self::InvalidState { tgid, expected } => {
                write!(f, "CUDA process {tgid} not in expected state `{expected}`")
            }
            Self::OutOfMemory {
                tgid,
                requested,
                available,
            } => write!(
                f,
                "CUDA process {tgid} checkpoint OOM: requested {requested} bytes, available {available} bytes"
            ),
            Self::OperationFailed { tgid, reason } => {
                write!(f, "CUDA process {tgid} operation failed: {reason}")
            }
            Self::StorageError(msg) => write!(f, "custom storage sink error: {msg}"),
        }
    }
}

impl std::error::Error for CudaDriverError {}

/// Errors returned by [`GpuSnapshotOrchestrator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotError {
    /// Sandbox has no assigned GPUs.
    NoAssignedGpus,
    /// Locking a CUDA process failed or timed out; all locked processes were unlocked.
    LockFailed(CudaDriverError),
    /// Pre-checkpoint eligibility check refused the snapshot BEFORE any checkpoint call.
    NotCheckpointable(Vec<NonCheckpointableReason>),
    /// `SigsegvLock` intercepted a fault on the CUDA restore thread TID and aborted
    /// immediately to prevent deadlock (gVisor #17899).
    RestoreThreadFaulted {
        tgid: u32,
        tid: u32,
        fault_addr: u64,
    },
    /// Lease-deadline fence fired; aborted immediately without hanging.
    Fenced,
    /// Target hardware, PCI ID, driver version, or slice profile does not match snapshot.
    HardwareMismatch { reason: String },
    /// Underlying CUDA driver error.
    Driver(CudaDriverError),
    /// Guest RAM limit exceeded during checkpoint or restore.
    OutOfMemory { requested: u64, available: u64 },
    /// Pinned-extent copy or validation failed.
    Pinned(PinnedError),
    /// NVIDIA proxy or gate error.
    Nvidia(NvidiaError),
    /// Passthrough / in-flight drain error.
    Passthrough(PassthroughError),
    /// Process control error.
    ProcessControl(String),
    /// Custom storage mode requested without providing a [`CustomStorageSink`].
    MissingCustomStorageSink,
    /// Snapshot binary encoding/decoding failed.
    CodecError(String),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAssignedGpus => write!(f, "sandbox has no assigned GPUs"),
            Self::LockFailed(e) => write!(f, "CUDA lock phase failed: {e}"),
            Self::NotCheckpointable(reasons) => {
                write!(
                    f,
                    "GPU state not checkpointable ({} blocker(s))",
                    reasons.len()
                )
            }
            Self::RestoreThreadFaulted {
                tgid,
                tid,
                fault_addr,
            } => write!(
                f,
                "SigsegvLock watchdog aborted: CUDA restore thread tid {tid} (tgid {tgid}) faulted at 0x{fault_addr:x}"
            ),
            Self::Fenced => write!(f, "GPU snapshot aborted by urgent lease-deadline fence"),
            Self::HardwareMismatch { reason } => write!(f, "restore target mismatch: {reason}"),
            Self::Driver(e) => write!(f, "CUDA driver error: {e}"),
            Self::OutOfMemory {
                requested,
                available,
            } => write!(
                f,
                "sandbox out of memory: requested {requested} bytes, available {available} bytes"
            ),
            Self::Pinned(e) => write!(f, "pinned extent error: {e}"),
            Self::Nvidia(e) => write!(f, "NVIDIA proxy error: {e}"),
            Self::Passthrough(e) => write!(f, "passthrough error: {e}"),
            Self::ProcessControl(msg) => write!(f, "process control error: {msg}"),
            Self::MissingCustomStorageSink => {
                write!(f, "CustomStorage mode requires a CustomStorageSink")
            }
            Self::CodecError(msg) => write!(f, "GPU snapshot codec error: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<PinnedError> for SnapshotError {
    fn from(e: PinnedError) -> Self {
        Self::Pinned(e)
    }
}

impl From<NvidiaError> for SnapshotError {
    fn from(e: NvidiaError) -> Self {
        Self::Nvidia(e)
    }
}

impl From<PassthroughError> for SnapshotError {
    fn from(e: PassthroughError) -> Self {
        match e {
            PassthroughError::Fenced => Self::Fenced,
            other => Self::Passthrough(other),
        }
    }
}

impl From<CudaDriverError> for SnapshotError {
    fn from(e: CudaDriverError) -> Self {
        Self::Driver(e)
    }
}

// ---------------------------------------------------------------------------
// Runtime Boundary Traits
// ---------------------------------------------------------------------------

/// Warden-side process, memory-accounting, and `SigsegvLock` control boundary.
pub trait SandboxProcessControl {
    /// Enumerate EVERY task across EVERY process (leaders AND non-leader threads).
    fn all_tasks(&self) -> Vec<TaskInfo>;

    /// Pause a single non-CUDA process (thread group) while CUDA processes keep running.
    fn pause_process(&mut self, tgid: u32) -> Result<(), SnapshotError>;

    /// Resume a single previously paused process.
    fn resume_process(&mut self, tgid: u32) -> Result<(), SnapshotError>;

    /// Pause ALL remaining tasks in the sandbox (stop-the-world).
    fn stop_the_world(&mut self) -> Result<(), SnapshotError>;

    /// Resume ALL tasks in the sandbox.
    fn resume_all(&mut self) -> Result<(), SnapshotError>;

    /// Base sandbox RAM limit (excluding temporary GPU checkpoint headroom).
    fn base_memory_limit_bytes(&self) -> u64;

    /// Currently configured temporary GPU checkpoint headroom bytes.
    fn memory_headroom_bytes(&self) -> u64;

    /// Currently resident guest anonymous RAM bytes.
    fn memory_usage_bytes(&self) -> u64;

    /// Optional bounded resident window for spilling checkpoint pages to disk.
    fn spill_window_bytes(&self) -> Option<u64>;

    /// Configure the bounded resident spill window (inherited by clones before restore).
    fn set_spill_window(&mut self, window_bytes: Option<u64>);

    /// Total checkpoint bytes currently spilled to disk outside resident RAM.
    fn spilled_bytes(&self) -> u64;

    /// Set the table-persisted GPU checkpoint headroom (effective limit = base + headroom).
    fn set_memory_headroom(&mut self, headroom_bytes: u64);

    /// Charge `bytes` of guest anonymous RAM (or bounded spill window) for a GPU checkpoint.
    fn allocate_guest_anonymous_ram(&mut self, bytes: u64) -> Result<(), SnapshotError>;

    /// Release `bytes` of guest anonymous RAM (and spilled bytes) upon CUDA unlock.
    fn free_guest_anonymous_ram(&mut self, bytes: u64);

    /// Park a guest task that faulted on a released GPU mapping (`SigsegvLock`).
    fn park_faulted_task(&mut self, tid: u32, fault_addr: u64);

    /// Unpark all parked guest tasks after CUDA restore + unlock completes.
    fn unpark_all_tasks(&mut self) -> Vec<u32>;

    /// Return the sorted list of currently parked task TIDs.
    fn parked_tasks(&self) -> Vec<u32>;

    /// Drain any device-mapping faults observed during checkpoint or restore so
    /// the orchestrator can park guest threads or trip the restore-thread watchdog.
    fn drain_device_mapping_faults(&mut self) -> Vec<DeviceMappingFault>;

    /// Enqueue a device-mapping fault observed during checkpoint or restore.
    fn report_device_mapping_fault(&mut self, fault: DeviceMappingFault);
}

/// Zero-copy GPU memory sink for R615+ / CUDA 13.4+ custom-storage checkpoints.
pub trait CustomStorageSink {
    /// Stream raw GPU memory bytes into a warden-managed extent outside guest RAM
    /// accounting, returning a first-class [`GpuExtentRef`] for the manifest.
    fn write_gpu_extent(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        data: &[u8],
    ) -> Result<GpuExtentRef, SnapshotError>;

    /// Read GPU memory bytes back from a previously stored [`GpuExtentRef`].
    fn read_gpu_extent(&self, extent_ref: &GpuExtentRef) -> Result<Vec<u8>, SnapshotError>;

    /// Fixed GPU VRAM overhead reserved upfront for the checkpoint helper's primary context.
    fn helper_context_overhead_bytes(&self) -> u64;
}

/// CUDA checkpoint/restore driver interface (`cuda-checkpoint` / CUDA 570+ driver API).
///
/// Note on PID/TID namespaces: `tgid` and the TID returned by
/// [`Self::get_restore_thread_id`] are in the PID namespace of whichever process
/// executes the CUDA checkpoint operation — the **host** PID namespace for the
/// direct drivers (`LibcudaCheckpointDriver` and `CudaCheckpointCliDriver`), and
/// the **callee's** PID namespace (for example, guest PIDs inside a sandbox or
/// microVM) for `RemoteCudaCheckpointDriver`. The integration layer is responsible
/// for translating PIDs and TIDs when its caller and executor live in different
/// namespaces.
pub trait CudaCheckpointDriver {
    /// When `true`, checkpoints CUDA processes strictly sequentially to avoid
    /// job-file IPC contention.
    fn uses_job_file_ipc(&self) -> bool;

    /// Lock CUDA calls on `tgid` with `timeout`, letting in-flight GPU work and
    /// stream callbacks finish cleanly.
    fn lock_process(&mut self, tgid: u32, timeout: Duration) -> Result<(), CudaDriverError>;

    /// Unlock CUDA calls on `tgid` (and free any temporary host checkpoint RAM).
    fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError>;

    /// Query `cuCheckpointProcessGetRestoreThreadId` for `tgid` so `SigsegvLock`
    /// never parks the restore thread.
    fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError>;

    /// Checkpoint GPU state of `tgid` into either guest RAM or `custom_sink`.
    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<CheckpointArtifact, CudaDriverError>;

    /// Restore GPU state of `tgid` applying UUID `remapping`.
    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        artifact: &CheckpointArtifact,
        remapping: &DeviceRemapping,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<(), CudaDriverError>;
}

// ---------------------------------------------------------------------------
// GPU Snapshot & Restore Orchestrator
// ---------------------------------------------------------------------------

/// Orchestrates safe live GPU snapshots, source resume, and clone/restore.
#[derive(Clone, Debug)]
pub struct GpuSnapshotOrchestrator {
    config: SnapshotConfig,
}

impl GpuSnapshotOrchestrator {
    pub fn new(config: SnapshotConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> &SnapshotConfig {
        &self.config
    }

    /// Step 1: Discover EVERY CUDA process by scanning ALL tasks' FD tables
    /// (both thread-group leaders and non-leader threads — closing gVisor #16723).
    pub fn discover_cuda_processes<B: BrokerTransport>(
        proxy: &NvidiaProxy<B>,
        process_ctrl: &dyn SandboxProcessControl,
    ) -> BTreeSet<u32> {
        let gpu_fds: BTreeSet<GuestFd> = proxy
            .passthrough()
            .open_fds()
            .into_iter()
            .map(|fd| fd.guest_fd)
            .collect();

        let mut cuda_tgids = BTreeSet::new();
        for task in process_ctrl.all_tasks() {
            if task.open_device_fds.iter().any(|fd| gpu_fds.contains(fd)) {
                cuda_tgids.insert(task.tgid);
            }
        }
        cuda_tgids
    }

    /// Execute Steps 1–6 to produce a complete [`GpuSnapshotImage`] while the
    /// sandbox is stopped at Step 6, ready for [`Self::resume_source`] (live
    /// snapshot) or termination (stop snapshot).
    pub fn take_snapshot<'s, B: BrokerTransport>(
        &self,
        proxy: &NvidiaProxy<B>,
        pinned: &PinnedExtentTracker,
        backing: &dyn ExtentMemoryOps,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        mut custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<GpuSnapshotImage, SnapshotError> {
        if self.config.storage_mode == CheckpointStorageMode::CustomStorage && custom_sink.is_none()
        {
            return Err(SnapshotError::MissingCustomStorageSink);
        }
        if proxy.passthrough().in_flight_tracker().is_fenced() {
            return Err(SnapshotError::Fenced);
        }

        let hardware = GpuHardwareSpec::from_assigned(proxy.assigned_gpus())?;

        // Steps 1–3: Discover ALL CUDA processes (leaders + non-leaders), lock all
        // with gate OPEN, arm the gate, drain pre-arm state mutators, and re-verify
        // no newly opened CUDA process escaped locking before auditing checkpointability.
        let mut locked_tgids: Vec<u32> = Vec::new();
        let mut locked_set: BTreeSet<u32> = BTreeSet::new();
        let mut all_tgids: BTreeSet<u32>;
        const MAX_DISCOVERY_PASSES: usize = 4;
        let mut converged = false;

        for _ in 0..MAX_DISCOVERY_PASSES {
            let all_tasks = process_ctrl.all_tasks();
            all_tgids = all_tasks.iter().map(|t| t.tgid).collect();
            let discovered = Self::discover_cuda_processes(proxy, process_ctrl);
            let newly_discovered: Vec<u32> = discovered.difference(&locked_set).copied().collect();

            // Lock any newly discovered CUDA processes while the gate is OPEN so
            // in-flight CUDA calls and callbacks drain cleanly.
            for tgid in newly_discovered {
                if proxy.passthrough().in_flight_tracker().is_fenced() {
                    unlock_all_reverse(driver, &locked_tgids);
                    return Err(SnapshotError::Fenced);
                }
                if let Err(err) = driver.lock_process(tgid, self.config.lock_timeout) {
                    unlock_all_reverse(driver, &locked_tgids);
                    return Err(SnapshotError::LockFailed(err));
                }
                locked_tgids.push(tgid);
                locked_set.insert(tgid);
            }

            // Arm the gate ONLY AFTER all currently discovered locks returned.
            if let Err(err) = proxy.arm_gate_after_locks(true) {
                unlock_all_reverse(driver, &locked_tgids);
                return Err(SnapshotError::from(err));
            }

            // Drain any pre-arm device opens / state-creating ioctls before checking convergence.
            if let Err(err) = proxy
                .gate()
                .wait_active_mutators_drain(self.config.ioctl_drain_timeout)
            {
                unlock_all_reverse(driver, &locked_tgids);
                proxy.open_gate();
                return Err(SnapshotError::from(err));
            }

            // Re-scan after gate is armed and pre-arm mutators drained to guarantee
            // no process opened a GPU descriptor during the lock window.
            let post_arm_cuda = Self::discover_cuda_processes(proxy, process_ctrl);
            if post_arm_cuda.is_subset(&locked_set) {
                let _ = all_tgids;
                converged = true;
                break;
            }
            // Open gate before locking newly discovered processes so locks never deadlock.
            proxy.open_gate();
        }

        if !converged {
            unlock_all_reverse(driver, &locked_tgids);
            proxy.open_gate();
            return Err(SnapshotError::ProcessControl(
                "CUDA process discovery did not converge before snapshot".into(),
            ));
        }

        let all_tasks = process_ctrl.all_tasks();
        let all_tgids: BTreeSet<u32> = all_tasks.iter().map(|t| t.tgid).collect();
        let non_cuda_tgids: Vec<u32> = all_tgids.difference(&locked_set).copied().collect();

        if let Err(reasons) = proxy.check_checkpointable() {
            // Pre-checkpoint refusal BEFORE any checkpoint() call; sandbox stays healthy.
            unlock_all_reverse(driver, &locked_tgids);
            proxy.open_gate();
            return Err(SnapshotError::NotCheckpointable(reasons));
        }

        // Step 4: Table-persisted memory headroom (exact tracked GPU VRAM in use).
        let tracked_vram_bytes = proxy.total_device_vram_bytes();
        let headroom_bytes = match self.config.storage_mode {
            CheckpointStorageMode::GuestRam => {
                if let Some(window) = process_ctrl.spill_window_bytes() {
                    tracked_vram_bytes.min(window)
                } else {
                    tracked_vram_bytes
                }
            }
            CheckpointStorageMode::CustomStorage => 0,
        };
        process_ctrl.set_memory_headroom(headroom_bytes);

        // Step 5: Pause non-CUDA processes; keep CUDA processes runnable during checkpoint.
        let mut paused_non_cuda = Vec::with_capacity(non_cuda_tgids.len());
        for &tgid in &non_cuda_tgids {
            if let Err(err) = process_ctrl.pause_process(tgid) {
                rollback_snapshot_state(
                    proxy,
                    driver,
                    process_ctrl,
                    &hardware.gpu_uuids,
                    &locked_tgids,
                    &[],
                    &paused_non_cuda,
                    0,
                    custom_sink
                        .as_deref()
                        .map(|s| s as &(dyn CustomStorageSink + 's)),
                );
                return Err(err);
            }
            paused_non_cuda.push(tgid);
        }

        // Record each CUDA process's restore thread TID for the SigsegvLock watchdog.
        let mut restore_tids: BTreeMap<u32, Option<u32>> = BTreeMap::new();
        for &tgid in &locked_tgids {
            match driver.get_restore_thread_id(tgid) {
                Ok(tid) => {
                    restore_tids.insert(tgid, tid);
                }
                Err(err) => {
                    rollback_snapshot_state(
                        proxy,
                        driver,
                        process_ctrl,
                        &hardware.gpu_uuids,
                        &locked_tgids,
                        &[],
                        &paused_non_cuda,
                        0,
                        custom_sink
                            .as_deref()
                            .map(|s| s as &(dyn CustomStorageSink + 's)),
                    );
                    return Err(SnapshotError::Driver(err));
                }
            }
        }

        // Run CUDA checkpoints (sequentially when job-file IPC is active).
        let mut checkpointed = Vec::with_capacity(locked_tgids.len());
        let mut total_guest_ram_bytes = 0u64;
        let mut all_custom_extents = Vec::new();

        for &tgid in &locked_tgids {
            if proxy.passthrough().in_flight_tracker().is_fenced() {
                rollback_snapshot_state(
                    proxy,
                    driver,
                    process_ctrl,
                    &hardware.gpu_uuids,
                    &locked_tgids,
                    &checkpointed,
                    &paused_non_cuda,
                    total_guest_ram_bytes,
                    custom_sink
                        .as_deref()
                        .map(|s| s as &(dyn CustomStorageSink + 's)),
                );
                return Err(SnapshotError::Fenced);
            }

            // Process any device-mapping faults before checkpoint with watchdog.
            if let Err(err) = handle_device_faults_with_watchdog(process_ctrl, &restore_tids) {
                rollback_snapshot_state(
                    proxy,
                    driver,
                    process_ctrl,
                    &hardware.gpu_uuids,
                    &locked_tgids,
                    &checkpointed,
                    &paused_non_cuda,
                    total_guest_ram_bytes,
                    custom_sink
                        .as_deref()
                        .map(|s| s as &(dyn CustomStorageSink + 's)),
                );
                return Err(err);
            }

            let artifact = match driver.checkpoint_process(
                tgid,
                self.config.storage_mode,
                process_ctrl,
                custom_sink.as_deref_mut(),
            ) {
                Ok(art) => art,
                Err(err) => {
                    rollback_snapshot_state(
                        proxy,
                        driver,
                        process_ctrl,
                        &hardware.gpu_uuids,
                        &locked_tgids,
                        &checkpointed,
                        &paused_non_cuda,
                        total_guest_ram_bytes,
                        custom_sink
                            .as_deref()
                            .map(|s| s as &(dyn CustomStorageSink + 's)),
                    );
                    return Err(SnapshotError::Driver(err));
                }
            };

            total_guest_ram_bytes = total_guest_ram_bytes.saturating_add(artifact.guest_ram_bytes);
            all_custom_extents.extend(artifact.custom_extents.iter().copied());
            checkpointed.push(CheckpointedProcess {
                tgid,
                restore_thread_tid: restore_tids.get(&tgid).copied().flatten(),
                artifact,
            });

            // Check faults emitted during the checkpoint call itself (after recording
            // `checkpointed` so rollback restores this process before unlocking!).
            if let Err(err) = handle_device_faults_with_watchdog(process_ctrl, &restore_tids) {
                rollback_snapshot_state(
                    proxy,
                    driver,
                    process_ctrl,
                    &hardware.gpu_uuids,
                    &locked_tgids,
                    &checkpointed,
                    &paused_non_cuda,
                    total_guest_ram_bytes,
                    custom_sink
                        .as_deref()
                        .map(|s| s as &(dyn CustomStorageSink + 's)),
                );
                return Err(err);
            }
        }

        // Step 6: Stop the world FIRST so no new ioctls or faults can start, THEN
        // drain any remaining in-flight host ioctls (aborts immediately on lease fence),
        // drain any final device-mapping faults, and copy driver-pinned guest extents.
        if let Err(err) = process_ctrl.stop_the_world() {
            rollback_snapshot_state(
                proxy,
                driver,
                process_ctrl,
                &hardware.gpu_uuids,
                &locked_tgids,
                &checkpointed,
                &paused_non_cuda,
                total_guest_ram_bytes,
                custom_sink
                    .as_deref()
                    .map(|s| s as &(dyn CustomStorageSink + 's)),
            );
            return Err(err);
        }

        if let Err(err) = proxy
            .passthrough()
            .in_flight_tracker()
            .wait_quiesced_drain(self.config.ioctl_drain_timeout)
        {
            let _ = process_ctrl.resume_all();
            rollback_snapshot_state(
                proxy,
                driver,
                process_ctrl,
                &hardware.gpu_uuids,
                &locked_tgids,
                &checkpointed,
                &paused_non_cuda,
                total_guest_ram_bytes,
                custom_sink
                    .as_deref()
                    .map(|s| s as &(dyn CustomStorageSink + 's)),
            );
            return Err(SnapshotError::from(err));
        }

        if let Err(err) = handle_device_faults_with_watchdog(process_ctrl, &restore_tids) {
            let _ = process_ctrl.resume_all();
            rollback_snapshot_state(
                proxy,
                driver,
                process_ctrl,
                &hardware.gpu_uuids,
                &locked_tgids,
                &checkpointed,
                &paused_non_cuda,
                total_guest_ram_bytes,
                custom_sink
                    .as_deref()
                    .map(|s| s as &(dyn CustomStorageSink + 's)),
            );
            return Err(err);
        }

        let pinned_extents = match pinned.copy_pinned_during_pause(true, backing) {
            Ok(records) => records,
            Err(err) => {
                let _ = process_ctrl.resume_all();
                rollback_snapshot_state(
                    proxy,
                    driver,
                    process_ctrl,
                    &hardware.gpu_uuids,
                    &locked_tgids,
                    &checkpointed,
                    &paused_non_cuda,
                    total_guest_ram_bytes,
                    custom_sink
                        .as_deref()
                        .map(|s| s as &(dyn CustomStorageSink + 's)),
                );
                return Err(SnapshotError::Pinned(err));
            }
        };

        let state = GpuSnapshotState {
            headroom_bytes,
            tracked_vram_bytes,
            guest_ram_checkpoint_bytes: total_guest_ram_bytes,
            spilled_bytes: process_ctrl.spilled_bytes(),
            spill_window_bytes: process_ctrl.spill_window_bytes(),
            storage_mode: self.config.storage_mode,
            gate_armed: true,
            parked_tasks: process_ctrl.parked_tasks(),
            object_tree: proxy.snapshot_object_tree(),
        };

        Ok(GpuSnapshotImage {
            hardware,
            state,
            cuda_processes: checkpointed,
            pinned_extents,
            custom_storage_extents: all_custom_extents,
        })
    }

    /// Step 7a: Resume the live source sandbox immediately after [`Self::take_snapshot`].
    ///
    /// Restores GPU state onto the same GPUs (identity UUID mapping), unlocks
    /// CUDA processes (freeing checkpoint host RAM), drops headroom to 0,
    /// unparks faulted threads, resumes all tasks, and opens the proxy gate.
    /// On failure, the world stays stopped and the proxy gate stays closed;
    /// the caller fences the proxy gate, which wakes any guest call waiting on it,
    /// and then terminates the sandbox.
    pub fn resume_source<'s, B: BrokerTransport>(
        &self,
        image: &GpuSnapshotImage,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<RestoreReport, SnapshotError> {
        let remapping = DeviceRemapping::identity(&image.hardware.gpu_uuids);
        self.finish_restore(image, proxy, process_ctrl, driver, custom_sink, remapping)
    }

    /// Step 7b: Clone or restore a [`GpuSnapshotImage`] onto target GPU(s).
    ///
    /// Enforces exact hardware + PCI ID + driver version match, computes
    /// `old_uuid -> new_uuid` remapping, inherits table-persisted memory
    /// headroom & parked tasks BEFORE restoring, restores CUDA state, unlocks,
    /// drops headroom, unparks faulted threads, resumes all tasks, and opens
    /// the gate. On failure after arming the gate, the world stays stopped and
    /// the proxy gate stays closed; the caller fences the proxy gate, which wakes any guest call waiting on it,
    /// and then terminates the sandbox.
    pub fn restore_from_snapshot<'s, B: BrokerTransport>(
        &self,
        image: &GpuSnapshotImage,
        target_proxy: &NvidiaProxy<B>,
        target_process_ctrl: &mut dyn SandboxProcessControl,
        target_driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<RestoreReport, SnapshotError> {
        // Strict hardware + PCI ID + driver version check + UUID remapping.
        if image.state.storage_mode == CheckpointStorageMode::CustomStorage && custom_sink.is_none()
        {
            return Err(SnapshotError::MissingCustomStorageSink);
        }
        let remapping = DeviceRemapping::compute(&image.hardware, target_proxy.assigned_gpus())?;

        // Reconstruct RM object tree on target proxy from snapshot state.
        let restored_tree = RmObjectTree::from_snapshot(&image.state.object_tree)
            .map_err(|e| SnapshotError::CodecError(e.to_string()))?;
        target_proxy.with_object_tree_mut(|t| *t = restored_tree);

        // Inherit armed gate state before restore so guest cannot race restore.
        if image.state.gate_armed {
            target_proxy.arm_gate_after_locks(true)?;
        }

        // Inherit spill window & table-persisted memory headroom BEFORE loading
        // checkpoint guest RAM so clones never OOM at their base limit or spill window.
        target_process_ctrl.set_spill_window(image.state.spill_window_bytes);
        target_process_ctrl.set_memory_headroom(image.state.headroom_bytes);
        if image.state.guest_ram_checkpoint_bytes > 0
            && let Err(err) = target_process_ctrl
                .allocate_guest_anonymous_ram(image.state.guest_ram_checkpoint_bytes)
        {
            cleanup_restore_failure(target_process_ctrl, 0);
            return Err(err);
        }

        // Inherit parked tasks from snapshot table state.
        for &tid in &image.state.parked_tasks {
            target_process_ctrl.park_faulted_task(tid, 0);
        }

        self.finish_restore(
            image,
            target_proxy,
            target_process_ctrl,
            target_driver,
            custom_sink,
            remapping,
        )
    }

    /// Convenience helper running a complete live snapshot + source resume.
    pub fn live_snapshot_and_resume<'s, B: BrokerTransport>(
        &self,
        proxy: &NvidiaProxy<B>,
        pinned: &PinnedExtentTracker,
        backing: &dyn ExtentMemoryOps,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        mut custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<(GpuSnapshotImage, RestoreReport), SnapshotError> {
        let image = self.take_snapshot(
            proxy,
            pinned,
            backing,
            process_ctrl,
            driver,
            custom_sink.as_deref_mut(),
        )?;
        let sink_ro: Option<&(dyn CustomStorageSink + 's)> = custom_sink
            .as_deref()
            .map(|s| s as &(dyn CustomStorageSink + 's));
        let report = self.resume_source(&image, proxy, process_ctrl, driver, sink_ro)?;
        Ok((image, report))
    }

    /// Restore and unlock every checkpointed CUDA process, then resume tasks and
    /// open the proxy gate. On any error, the world stays stopped and the proxy
    /// gate stays closed; the caller fences the proxy gate, which wakes any guest call waiting on it,
    /// and then terminates the sandbox.
    #[allow(clippy::too_many_arguments)]
    fn finish_restore<'s, B: BrokerTransport>(
        &self,
        image: &GpuSnapshotImage,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
        remapping: DeviceRemapping,
    ) -> Result<RestoreReport, SnapshotError> {
        // Track exact remaining unfreed guest RAM so error paths never double-free
        // across multiple processes and never leak on source-resume aborts.
        let mut remaining_guest_ram = image.state.guest_ram_checkpoint_bytes;

        if image.state.storage_mode == CheckpointStorageMode::CustomStorage && custom_sink.is_none()
        {
            cleanup_restore_failure(process_ctrl, remaining_guest_ram);
            return Err(SnapshotError::MissingCustomStorageSink);
        }
        if proxy.passthrough().in_flight_tracker().is_fenced() {
            cleanup_restore_failure(process_ctrl, remaining_guest_ram);
            return Err(SnapshotError::Fenced);
        }

        let inherited_headroom = process_ctrl.memory_headroom_bytes();
        let mut restore_tids: BTreeMap<u32, Option<u32>> = BTreeMap::new();
        for proc_rec in &image.cuda_processes {
            let tid = match driver.get_restore_thread_id(proc_rec.tgid) {
                Ok(t) => t.or(proc_rec.restore_thread_tid),
                Err(err) => {
                    cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                    return Err(SnapshotError::Driver(err));
                }
            };
            restore_tids.insert(proc_rec.tgid, tid);
        }

        let mut restored_tgids = Vec::with_capacity(image.cuda_processes.len());
        for proc_rec in &image.cuda_processes {
            if proxy.passthrough().in_flight_tracker().is_fenced() {
                cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                return Err(SnapshotError::Fenced);
            }

            // Watchdog before restore (gVisor #17899).
            if let Err(err) = handle_device_faults_with_watchdog(process_ctrl, &restore_tids) {
                cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                return Err(err);
            }

            if let Err(err) = driver.restore_process(
                proc_rec.tgid,
                &proc_rec.artifact,
                &remapping,
                process_ctrl,
                custom_sink,
            ) {
                cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                return Err(SnapshotError::Driver(err));
            }

            // Watchdog after restore call.
            if let Err(err) = handle_device_faults_with_watchdog(process_ctrl, &restore_tids) {
                let _ = driver.unlock_process(proc_rec.tgid);
                cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                return Err(err);
            }

            if let Err(err) = driver.unlock_process(proc_rec.tgid) {
                cleanup_restore_failure(process_ctrl, remaining_guest_ram);
                return Err(SnapshotError::Driver(err));
            }

            if proc_rec.artifact.guest_ram_bytes > 0 {
                let to_free = proc_rec.artifact.guest_ram_bytes.min(remaining_guest_ram);
                process_ctrl.free_guest_anonymous_ram(to_free);
                remaining_guest_ram = remaining_guest_ram.saturating_sub(to_free);
            }
            restored_tgids.push(proc_rec.tgid);
        }

        if proxy.passthrough().in_flight_tracker().is_fenced() {
            cleanup_restore_failure(process_ctrl, remaining_guest_ram);
            return Err(SnapshotError::Fenced);
        }

        // Drop headroom back to 0 at unlock, unpark faulted tasks, resume all, then open gate.
        let dropped_headroom_bytes = process_ctrl.memory_headroom_bytes();
        process_ctrl.set_memory_headroom(0);
        let unparked_tasks = process_ctrl.unpark_all_tasks();
        if let Err(err) = process_ctrl.resume_all() {
            if remaining_guest_ram > 0 {
                process_ctrl.free_guest_anonymous_ram(remaining_guest_ram);
            }
            return Err(err);
        }
        proxy.open_gate();

        Ok(RestoreReport {
            remapping,
            restored_tgids,
            inherited_headroom_bytes: inherited_headroom,
            dropped_headroom_bytes,
            unparked_tasks,
            restored_pinned_extents: image.pinned_extents.len(),
        })
    }
}

fn cleanup_restore_failure(process_ctrl: &mut dyn SandboxProcessControl, remaining_guest_ram: u64) {
    if remaining_guest_ram > 0 {
        process_ctrl.free_guest_anonymous_ram(remaining_guest_ram);
    }
    process_ctrl.set_memory_headroom(0);
    let _ = process_ctrl.unpark_all_tasks();
}

fn unlock_all_reverse(driver: &mut dyn CudaCheckpointDriver, locked_tgids: &[u32]) {
    for &tgid in locked_tgids.iter().rev() {
        let _ = driver.unlock_process(tgid);
    }
}

#[allow(clippy::too_many_arguments)]
fn rollback_snapshot_state<'s, B: BrokerTransport>(
    proxy: &NvidiaProxy<B>,
    driver: &mut dyn CudaCheckpointDriver,
    process_ctrl: &mut dyn SandboxProcessControl,
    source_uuids: &[GpuUuid],
    locked_tgids: &[u32],
    checkpointed: &[CheckpointedProcess],
    paused_non_cuda: &[u32],
    charged_guest_ram: u64,
    custom_sink: Option<&(dyn CustomStorageSink + 's)>,
) {
    // Restore already-checkpointed processes in place (identity UUID remap)
    // BEFORE unlocking so no process is left in Checkpointed state on abort.
    if !checkpointed.is_empty() {
        let identity = DeviceRemapping::identity(source_uuids);
        for rec in checkpointed.iter().rev() {
            let _ = driver.restore_process(
                rec.tgid,
                &rec.artifact,
                &identity,
                process_ctrl,
                custom_sink,
            );
        }
    }
    unlock_all_reverse(driver, locked_tgids);
    if charged_guest_ram > 0 {
        process_ctrl.free_guest_anonymous_ram(charged_guest_ram);
    }
    process_ctrl.set_memory_headroom(0);
    let _ = process_ctrl.unpark_all_tasks();
    for &tgid in paused_non_cuda.iter().rev() {
        let _ = process_ctrl.resume_process(tgid);
    }
    proxy.open_gate();
}

fn handle_device_faults_with_watchdog(
    process_ctrl: &mut dyn SandboxProcessControl,
    restore_tids: &BTreeMap<u32, Option<u32>>,
) -> Result<(), SnapshotError> {
    let faults = process_ctrl.drain_device_mapping_faults();
    for fault in faults {
        if let Some(Some(restore_tid)) = restore_tids.get(&fault.tgid)
            && *restore_tid == fault.tid
        {
            return Err(SnapshotError::RestoreThreadFaulted {
                tgid: fault.tgid,
                tid: fault.tid,
                fault_addr: fault.fault_addr,
            });
        }
        process_ctrl.park_faulted_task(fault.tid, fault.fault_addr);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Deterministic Binary Codec for GpuSnapshotImage (zero dependencies)
// ---------------------------------------------------------------------------

impl GpuSnapshotImage {
    /// Encode the complete [`GpuSnapshotImage`] into a deterministic binary blob.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&GPU_SNAPSHOT_MAGIC);
        out.extend_from_slice(&GPU_SNAPSHOT_VERSION.to_le_bytes());

        // Hardware spec.
        write_str(&mut out, &self.hardware.model_name);
        out.extend_from_slice(&self.hardware.pci_vendor_id.to_le_bytes());
        out.extend_from_slice(&self.hardware.pci_device_id.to_le_bytes());
        write_str(&mut out, &self.hardware.driver_version);
        write_opt_str(&mut out, self.hardware.slice_profile.as_deref());
        write_u32(&mut out, self.hardware.gpu_uuids.len() as u32);
        for u in &self.hardware.gpu_uuids {
            out.extend_from_slice(u.as_bytes());
        }

        // Snapshot state.
        out.extend_from_slice(&self.state.headroom_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.tracked_vram_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.guest_ram_checkpoint_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.spilled_bytes.to_le_bytes());
        write_opt_u64(&mut out, self.state.spill_window_bytes);
        out.push(self.state.storage_mode as u8);
        out.push(u8::from(self.state.gate_armed));
        write_u32(&mut out, self.state.parked_tasks.len() as u32);
        for &tid in &self.state.parked_tasks {
            write_u32(&mut out, tid);
        }

        // Object tree snapshot.
        out.extend_from_slice(&self.state.object_tree.total_device_vram_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.object_tree.total_uvm_bytes.to_le_bytes());
        write_u32(&mut out, self.state.object_tree.entries.len() as u32);
        for entry in &self.state.object_tree.entries {
            write_u32(&mut out, entry.client.0);
            write_u32(&mut out, entry.object.0);
            write_opt_u32(&mut out, entry.parent.map(|p| p.0));
            encode_rm_kind(&mut out, entry.kind);
            write_u32(&mut out, entry.extra_deps.len() as u32);
            for &(c, o) in &entry.extra_deps {
                write_u32(&mut out, c.0);
                write_u32(&mut out, o.0);
            }
        }

        // CUDA processes.
        write_u32(&mut out, self.cuda_processes.len() as u32);
        for proc_rec in &self.cuda_processes {
            write_u32(&mut out, proc_rec.tgid);
            write_opt_u32(&mut out, proc_rec.restore_thread_tid);
            write_bytes(&mut out, &proc_rec.artifact.opaque_driver_bytes);
            out.extend_from_slice(&proc_rec.artifact.guest_ram_bytes.to_le_bytes());
            write_u32(&mut out, proc_rec.artifact.custom_extents.len() as u32);
            for ext in &proc_rec.artifact.custom_extents {
                encode_gpu_extent_ref(&mut out, ext);
            }
        }

        // Pinned extents.
        write_u32(&mut out, self.pinned_extents.len() as u32);
        for rec in &self.pinned_extents {
            out.extend_from_slice(&rec.pin_id.0.to_le_bytes());
            write_u32(&mut out, rec.owner_fd.0);
            out.extend_from_slice(&rec.address_space.0.to_le_bytes());
            out.extend_from_slice(&rec.guest_range.start.to_le_bytes());
            out.extend_from_slice(&rec.guest_range.len.to_le_bytes());
            out.extend_from_slice(&rec.extent.region.0.to_le_bytes());
            out.extend_from_slice(&rec.extent.offset.to_le_bytes());
            out.extend_from_slice(&rec.extent.len.to_le_bytes());
            write_bytes(&mut out, &rec.bytes);
        }

        // Top-level custom storage extent refs.
        write_u32(&mut out, self.custom_storage_extents.len() as u32);
        for ext in &self.custom_storage_extents {
            encode_gpu_extent_ref(&mut out, ext);
        }

        out
    }

    /// Decode a [`GpuSnapshotImage`] from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = ByteReader { buf: bytes, pos: 0 };
        let magic = r.read_fixed::<4>()?;
        if magic != GPU_SNAPSHOT_MAGIC {
            return Err(SnapshotError::CodecError(
                "invalid GPU snapshot magic".into(),
            ));
        }
        let version = r.read_u16()?;
        if version != GPU_SNAPSHOT_VERSION {
            return Err(SnapshotError::CodecError(format!(
                "unsupported GPU snapshot version {version}"
            )));
        }

        // Hardware spec.
        const MAX_SNAPSHOT_RECORDS: usize = 1_000_000;
        const GPU_EXTENT_REF_WIRE_LEN: usize = 33 + 24 + 16 + 4 + 8;

        let model_name = r.read_str()?;
        let pci_vendor_id = r.read_u16()?;
        let pci_device_id = r.read_u16()?;
        let driver_version = r.read_str()?;
        let slice_profile = r.read_opt_str()?;
        let (uuid_count, uuid_cap) =
            r.read_bounded_count(16, crate::nvidia::NV_MAX_DEVICES, "gpu_uuids")?;
        let mut gpu_uuids = Vec::with_capacity(uuid_cap);
        for _ in 0..uuid_count {
            gpu_uuids.push(GpuUuid(r.read_fixed::<16>()?));
        }
        let hardware = GpuHardwareSpec {
            model_name,
            pci_vendor_id,
            pci_device_id,
            driver_version,
            slice_profile,
            gpu_uuids,
        };

        // Snapshot state.
        let headroom_bytes = r.read_u64()?;
        let tracked_vram_bytes = r.read_u64()?;
        let guest_ram_checkpoint_bytes = r.read_u64()?;
        let spilled_bytes = r.read_u64()?;
        let spill_window_bytes = r.read_opt_u64()?;
        let storage_mode = match r.read_u8()? {
            0 => CheckpointStorageMode::GuestRam,
            1 => CheckpointStorageMode::CustomStorage,
            other => {
                return Err(SnapshotError::CodecError(format!(
                    "invalid storage mode {other}"
                )));
            }
        };
        let gate_armed = r.read_bool("gate_armed")?;
        let (parked_count, parked_cap) =
            r.read_bounded_count(4, MAX_SNAPSHOT_RECORDS, "parked_tasks")?;
        let mut parked_tasks = Vec::with_capacity(parked_cap);
        for _ in 0..parked_count {
            parked_tasks.push(r.read_u32()?);
        }

        // Object tree.
        let total_device_vram_bytes = r.read_u64()?;
        let total_uvm_bytes = r.read_u64()?;
        let (entry_count, entry_cap) =
            r.read_bounded_count(14, MAX_SNAPSHOT_RECORDS, "object_tree.entries")?;
        let mut entries = Vec::with_capacity(entry_cap);
        for _ in 0..entry_count {
            let client = RmClientHandle(r.read_u32()?);
            let object = RmObjectHandle(r.read_u32()?);
            let parent = r.read_opt_u32()?.map(RmObjectHandle);
            let kind = decode_rm_kind(&mut r)?;
            let (dep_count, dep_cap) =
                r.read_bounded_count(8, MAX_SNAPSHOT_RECORDS, "object_tree.extra_deps")?;
            let mut extra_deps = Vec::with_capacity(dep_cap);
            for _ in 0..dep_count {
                extra_deps.push((RmClientHandle(r.read_u32()?), RmObjectHandle(r.read_u32()?)));
            }
            entries.push(RmObjectSnapshotEntry {
                client,
                object,
                parent,
                kind,
                extra_deps,
            });
        }
        let object_tree = RmObjectTreeSnapshot {
            entries,
            total_device_vram_bytes,
            total_uvm_bytes,
        };

        // CUDA processes.
        let (proc_count, proc_cap) =
            r.read_bounded_count(21, MAX_SNAPSHOT_RECORDS, "cuda_processes")?;
        let mut cuda_processes = Vec::with_capacity(proc_cap);
        for _ in 0..proc_count {
            let tgid = r.read_u32()?;
            let restore_thread_tid = r.read_opt_u32()?;
            let opaque_driver_bytes = r.read_bytes()?;
            let guest_ram_bytes = r.read_u64()?;
            let (ext_count, ext_cap) = r.read_bounded_count(
                GPU_EXTENT_REF_WIRE_LEN,
                MAX_SNAPSHOT_RECORDS,
                "artifact.custom_extents",
            )?;
            let mut custom_extents = Vec::with_capacity(ext_cap);
            for _ in 0..ext_count {
                custom_extents.push(decode_gpu_extent_ref(&mut r)?);
            }
            cuda_processes.push(CheckpointedProcess {
                tgid,
                restore_thread_tid,
                artifact: CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes,
                    guest_ram_bytes,
                    custom_extents,
                },
            });
        }

        // Pinned extents.
        let (pin_count, pin_cap) =
            r.read_bounded_count(64, MAX_SNAPSHOT_RECORDS, "pinned_extents")?;
        let mut pinned_extents = Vec::with_capacity(pin_cap);
        for _ in 0..pin_count {
            let pin_id = PinId(r.read_u64()?);
            let owner_fd = BrokerFdId(r.read_u32()?);
            let address_space = AddressSpaceId(r.read_u64()?);
            let guest_range = GuestRange::new(r.read_u64()?, r.read_u64()?);
            let extent = ExtentRun {
                region: RegionId(r.read_u64()?),
                offset: r.read_u64()?,
                len: r.read_u64()?,
            };
            let bytes = r.read_bytes()?;
            if guest_range.end().is_none()
                || guest_range.len != extent.len
                || extent.offset.checked_add(extent.len).is_none()
                || extent.len != bytes.len() as u64
            {
                return Err(SnapshotError::CodecError(
                    "malformed pinned_extent range or byte length mismatch".into(),
                ));
            }
            pinned_extents.push(PinnedSnapshotRecord {
                pin_id,
                owner_fd,
                address_space,
                guest_range,
                extent,
                bytes,
            });
        }

        // Custom storage extents.
        let (custom_count, custom_cap) = r.read_bounded_count(
            GPU_EXTENT_REF_WIRE_LEN,
            MAX_SNAPSHOT_RECORDS,
            "custom_storage_extents",
        )?;
        let mut custom_storage_extents = Vec::with_capacity(custom_cap);
        for _ in 0..custom_count {
            custom_storage_extents.push(decode_gpu_extent_ref(&mut r)?);
        }

        if r.pos != r.buf.len() {
            return Err(SnapshotError::CodecError(format!(
                "trailing {} byte(s) in GPU snapshot",
                r.buf.len() - r.pos
            )));
        }

        Ok(Self {
            hardware,
            state: GpuSnapshotState {
                headroom_bytes,
                tracked_vram_bytes,
                guest_ram_checkpoint_bytes,
                spilled_bytes,
                spill_window_bytes,
                storage_mode,
                gate_armed,
                parked_tasks,
                object_tree,
            },
            cuda_processes,
            pinned_extents,
            custom_storage_extents,
        })
    }
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_opt_u32(out: &mut Vec<u8>, v: Option<u32>) {
    match v {
        Some(x) => {
            out.push(1);
            write_u32(out, x);
        }
        None => out.push(0),
    }
}

fn write_opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v {
        Some(x) => {
            out.push(1);
            out.extend_from_slice(&x.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
    write_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_bytes(out, s.as_bytes());
}

fn write_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            out.push(1);
            write_str(out, v);
        }
        None => out.push(0),
    }
}

fn encode_gpu_extent_ref(out: &mut Vec<u8>, ext: &GpuExtentRef) {
    out.extend_from_slice(&ext.blob_id.to_bytes());
    out.extend_from_slice(&ext.extent.region.0.to_le_bytes());
    out.extend_from_slice(&ext.extent.offset.to_le_bytes());
    out.extend_from_slice(&ext.extent.len.to_le_bytes());
    out.extend_from_slice(ext.gpu_uuid.as_bytes());
    write_u32(out, ext.tgid);
    out.extend_from_slice(&ext.byte_len.to_le_bytes());
}

fn encode_rm_kind(out: &mut Vec<u8>, kind: RmObjectKind) {
    match kind {
        RmObjectKind::RootClient => out.push(0),
        RmObjectKind::Device { virtual_gpu_index } => {
            out.push(1);
            write_u32(out, virtual_gpu_index);
        }
        RmObjectKind::SubDevice { virtual_gpu_index } => {
            out.push(2);
            write_u32(out, virtual_gpu_index);
        }
        RmObjectKind::ComputeContext => out.push(3),
        RmObjectKind::DeviceMemory { bytes } => {
            out.push(4);
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        RmObjectKind::HostPinnedMemory { pin_id } => {
            out.push(5);
            out.extend_from_slice(&pin_id.0.to_le_bytes());
        }
        RmObjectKind::UvmAllocation { bytes } => {
            out.push(6);
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        RmObjectKind::GraphicsContext => out.push(7),
        RmObjectKind::VideoContext => out.push(8),
        RmObjectKind::MigPartitionRef { gi_id, ci_id } => {
            out.push(9);
            write_u32(out, gi_id);
            write_u32(out, ci_id);
        }
        RmObjectKind::ImexSession => out.push(10),
        RmObjectKind::ShareableExportHandle => out.push(11),
        RmObjectKind::MulticastObject => out.push(12),
        RmObjectKind::EventOsDescriptor { broker_fd } => {
            out.push(13);
            write_u32(out, broker_fd.0);
        }
        RmObjectKind::MiscNonRestorable { class_id } => {
            out.push(14);
            write_u32(out, class_id);
        }
    }
}

struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SnapshotError::CodecError("length overflow".into()))?;
        if end > self.buf.len() {
            return Err(SnapshotError::CodecError(
                "unexpected EOF in snapshot".into(),
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_fixed<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        let s = self.read_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bounded_count(
        &mut self,
        min_entry_bytes: usize,
        max_count: usize,
        field: &'static str,
    ) -> Result<(usize, usize), SnapshotError> {
        let count = self.read_u32()? as usize;
        if count > max_count {
            return Err(SnapshotError::CodecError(format!(
                "{field} count {count} exceeds cap {max_count}"
            )));
        }
        if let Some(max_possible) = self.remaining().checked_div(min_entry_bytes)
            && count > max_possible
        {
            return Err(SnapshotError::CodecError(format!(
                "{field} count {count} exceeds remaining payload capacity ({max_possible})"
            )));
        }
        Ok((count, count.min(1024)))
    }

    fn read_bool(&mut self, field: &'static str) -> Result<bool, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(SnapshotError::CodecError(format!(
                "invalid boolean byte {v} for {field}"
            ))),
        }
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_fixed::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.read_fixed::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.read_fixed::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.read_fixed::<8>()?))
    }

    fn read_opt_u32(&mut self) -> Result<Option<u32>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u32()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }

    fn read_opt_u64(&mut self) -> Result<Option<u64>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, SnapshotError> {
        let len = self.read_u32()? as usize;
        Ok(self.read_slice(len)?.to_vec())
    }

    fn read_str(&mut self) -> Result<String, SnapshotError> {
        let bytes = self.read_bytes()?;
        String::from_utf8(bytes)
            .map_err(|_| SnapshotError::CodecError("invalid UTF-8 string".into()))
    }

    fn read_opt_str(&mut self) -> Result<Option<String>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }
}

fn decode_gpu_extent_ref(r: &mut ByteReader<'_>) -> Result<GpuExtentRef, SnapshotError> {
    let blob_id = BlobId::from_bytes(r.read_fixed::<33>()?);
    let extent = ExtentRun {
        region: RegionId(r.read_u64()?),
        offset: r.read_u64()?,
        len: r.read_u64()?,
    };
    let gpu_uuid = GpuUuid(r.read_fixed::<16>()?);
    let tgid = r.read_u32()?;
    let byte_len = r.read_u64()?;
    Ok(GpuExtentRef {
        blob_id,
        extent,
        gpu_uuid,
        tgid,
        byte_len,
    })
}

fn decode_rm_kind(r: &mut ByteReader<'_>) -> Result<RmObjectKind, SnapshotError> {
    match r.read_u8()? {
        0 => Ok(RmObjectKind::RootClient),
        1 => Ok(RmObjectKind::Device {
            virtual_gpu_index: r.read_u32()?,
        }),
        2 => Ok(RmObjectKind::SubDevice {
            virtual_gpu_index: r.read_u32()?,
        }),
        3 => Ok(RmObjectKind::ComputeContext),
        4 => Ok(RmObjectKind::DeviceMemory {
            bytes: r.read_u64()?,
        }),
        5 => Ok(RmObjectKind::HostPinnedMemory {
            pin_id: PinId(r.read_u64()?),
        }),
        6 => Ok(RmObjectKind::UvmAllocation {
            bytes: r.read_u64()?,
        }),
        7 => Ok(RmObjectKind::GraphicsContext),
        8 => Ok(RmObjectKind::VideoContext),
        9 => Ok(RmObjectKind::MigPartitionRef {
            gi_id: r.read_u32()?,
            ci_id: r.read_u32()?,
        }),
        10 => Ok(RmObjectKind::ImexSession),
        11 => Ok(RmObjectKind::ShareableExportHandle),
        12 => Ok(RmObjectKind::MulticastObject),
        13 => Ok(RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(r.read_u32()?),
        }),
        14 => Ok(RmObjectKind::MiscNonRestorable {
            class_id: r.read_u32()?,
        }),
        tag => Err(SnapshotError::CodecError(format!(
            "unknown RmObjectKind tag {tag}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Deterministic Mocks for End-to-End & Fault-Injection Testing
// ---------------------------------------------------------------------------

/// Deterministic mock [`SandboxProcessControl`] modeling task tables, pauses,
/// stop-the-world, memory headroom, spill windows, and `SigsegvLock` faults.
#[derive(Clone, Debug)]
pub struct MockSandboxProcessControl {
    tasks: Vec<TaskInfo>,
    paused_tgids: BTreeSet<u32>,
    world_stopped: bool,
    base_limit_bytes: u64,
    headroom_bytes: u64,
    usage_bytes: u64,
    checkpoint_resident_bytes: u64,
    spill_window_bytes: Option<u64>,
    spilled_bytes: u64,
    parked_tasks: BTreeSet<u32>,
    pending_faults: Vec<DeviceMappingFault>,
    pub pause_history: Vec<u32>,
    pub stw_count: usize,
    pub resume_all_count: usize,
}

impl MockSandboxProcessControl {
    pub fn new(base_limit_bytes: u64, initial_usage_bytes: u64) -> Self {
        Self {
            tasks: Vec::new(),
            paused_tgids: BTreeSet::new(),
            world_stopped: false,
            base_limit_bytes,
            headroom_bytes: 0,
            usage_bytes: initial_usage_bytes,
            checkpoint_resident_bytes: 0,
            spill_window_bytes: None,
            spilled_bytes: 0,
            parked_tasks: BTreeSet::new(),
            pending_faults: Vec::new(),
            pause_history: Vec::new(),
            stw_count: 0,
            resume_all_count: 0,
        }
    }

    pub fn set_spill_window(&mut self, window_bytes: Option<u64>) {
        self.spill_window_bytes = window_bytes;
    }

    pub fn add_task(&mut self, task: TaskInfo) {
        self.tasks.push(task);
    }

    pub fn inject_device_fault(&mut self, fault: DeviceMappingFault) {
        self.pending_faults.push(fault);
    }

    pub fn is_process_paused(&self, tgid: u32) -> bool {
        self.world_stopped || self.paused_tgids.contains(&tgid)
    }

    pub const fn is_world_stopped(&self) -> bool {
        self.world_stopped
    }
}

impl SandboxProcessControl for MockSandboxProcessControl {
    fn all_tasks(&self) -> Vec<TaskInfo> {
        self.tasks.clone()
    }

    fn pause_process(&mut self, tgid: u32) -> Result<(), SnapshotError> {
        self.paused_tgids.insert(tgid);
        self.pause_history.push(tgid);
        Ok(())
    }

    fn resume_process(&mut self, tgid: u32) -> Result<(), SnapshotError> {
        self.paused_tgids.remove(&tgid);
        Ok(())
    }

    fn stop_the_world(&mut self) -> Result<(), SnapshotError> {
        self.world_stopped = true;
        self.stw_count += 1;
        Ok(())
    }

    fn resume_all(&mut self) -> Result<(), SnapshotError> {
        self.world_stopped = false;
        self.paused_tgids.clear();
        self.resume_all_count += 1;
        Ok(())
    }

    fn base_memory_limit_bytes(&self) -> u64 {
        self.base_limit_bytes
    }

    fn memory_headroom_bytes(&self) -> u64 {
        self.headroom_bytes
    }

    fn memory_usage_bytes(&self) -> u64 {
        self.usage_bytes
    }

    fn spill_window_bytes(&self) -> Option<u64> {
        self.spill_window_bytes
    }

    fn set_spill_window(&mut self, window_bytes: Option<u64>) {
        self.spill_window_bytes = window_bytes;
    }

    fn spilled_bytes(&self) -> u64 {
        self.spilled_bytes
    }

    fn set_memory_headroom(&mut self, headroom_bytes: u64) {
        self.headroom_bytes = headroom_bytes;
    }

    fn allocate_guest_anonymous_ram(&mut self, bytes: u64) -> Result<(), SnapshotError> {
        let effective_limit = self.base_limit_bytes.saturating_add(self.headroom_bytes);
        let (resident_charge, spill_charge) = match self.spill_window_bytes {
            Some(window) => {
                let remaining_window = window.saturating_sub(self.checkpoint_resident_bytes);
                let resident = bytes.min(remaining_window);
                (resident, bytes.saturating_sub(resident))
            }
            None => (bytes, 0),
        };
        let available = effective_limit.saturating_sub(self.usage_bytes);
        if resident_charge > available {
            return Err(SnapshotError::OutOfMemory {
                requested: resident_charge,
                available,
            });
        }
        self.usage_bytes = self.usage_bytes.saturating_add(resident_charge);
        self.checkpoint_resident_bytes = self
            .checkpoint_resident_bytes
            .saturating_add(resident_charge);
        self.spilled_bytes = self.spilled_bytes.saturating_add(spill_charge);
        Ok(())
    }

    fn free_guest_anonymous_ram(&mut self, bytes: u64) {
        let spill_freed = bytes.min(self.spilled_bytes);
        self.spilled_bytes = self.spilled_bytes.saturating_sub(spill_freed);
        let resident_freed = bytes
            .saturating_sub(spill_freed)
            .min(self.checkpoint_resident_bytes);
        self.checkpoint_resident_bytes = self
            .checkpoint_resident_bytes
            .saturating_sub(resident_freed);
        self.usage_bytes = self.usage_bytes.saturating_sub(resident_freed);
    }

    fn park_faulted_task(&mut self, tid: u32, _fault_addr: u64) {
        self.parked_tasks.insert(tid);
    }

    fn unpark_all_tasks(&mut self) -> Vec<u32> {
        let list: Vec<u32> = self.parked_tasks.iter().copied().collect();
        self.parked_tasks.clear();
        list
    }

    fn parked_tasks(&self) -> Vec<u32> {
        self.parked_tasks.iter().copied().collect()
    }

    fn drain_device_mapping_faults(&mut self) -> Vec<DeviceMappingFault> {
        std::mem::take(&mut self.pending_faults)
    }

    fn report_device_mapping_fault(&mut self, fault: DeviceMappingFault) {
        self.pending_faults.push(fault);
    }
}

/// Per-process simulated state inside [`MockCudaCheckpointDriver`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MockCudaProcessState {
    Running,
    Locked,
    Checkpointed,
    Restored,
}

#[derive(Clone, Debug)]
struct MockCudaProcess {
    state: MockCudaProcessState,
    gpu_uuid: GpuUuid,
    vram_bytes: Vec<u8>,
    restore_thread_tid: Option<u32>,
}

/// Deterministic, realistic mock [`CudaCheckpointDriver`] supporting lock/timeout,
/// VRAM guest-RAM allocation OR [`CustomStorageSink`] streaming, UUID remapping,
/// restore-thread TID reporting, and fault injection.
#[derive(Clone, Debug)]
pub struct MockCudaCheckpointDriver {
    processes: BTreeMap<u32, MockCudaProcess>,
    job_file_ipc_mode: bool,
    pub fail_lock_timeout_tgid: Option<u32>,
    pub inject_fault_during_checkpoint: Option<DeviceMappingFault>,
    pub inject_fault_during_restore: Option<DeviceMappingFault>,
    pub lock_call_count: usize,
    pub unlock_call_count: usize,
    pub checkpoint_call_count: usize,
    pub restore_call_count: usize,
    pub checkpoint_sequence: Vec<u32>,
    pub applied_remappings: Vec<(u32, GpuUuid, GpuUuid)>,
}

impl Default for MockCudaCheckpointDriver {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MockCudaCheckpointDriver {
    pub fn new(job_file_ipc_mode: bool) -> Self {
        Self {
            processes: BTreeMap::new(),
            job_file_ipc_mode,
            fail_lock_timeout_tgid: None,
            inject_fault_during_checkpoint: None,
            inject_fault_during_restore: None,
            lock_call_count: 0,
            unlock_call_count: 0,
            checkpoint_call_count: 0,
            restore_call_count: 0,
            checkpoint_sequence: Vec::new(),
            applied_remappings: Vec::new(),
        }
    }

    /// Register a simulated CUDA process holding `vram_payload` on `gpu_uuid`.
    pub fn register_process(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        vram_payload: Vec<u8>,
        restore_thread_tid: Option<u32>,
    ) {
        self.processes.insert(
            tgid,
            MockCudaProcess {
                state: MockCudaProcessState::Running,
                gpu_uuid,
                vram_bytes: vram_payload,
                restore_thread_tid,
            },
        );
    }

    /// Inspect a simulated CUDA process's current lifecycle state.
    pub fn process_state(&self, tgid: u32) -> Option<MockCudaProcessState> {
        self.processes.get(&tgid).map(|p| p.state)
    }

    /// Inspect a simulated CUDA process's active GPU UUID (verifies remapping!).
    pub fn process_gpu_uuid(&self, tgid: u32) -> Option<GpuUuid> {
        self.processes.get(&tgid).map(|p| p.gpu_uuid)
    }

    /// Inspect a simulated CUDA process's live VRAM bytes.
    pub fn process_vram(&self, tgid: u32) -> Option<&[u8]> {
        self.processes.get(&tgid).map(|p| p.vram_bytes.as_slice())
    }
}

impl CudaCheckpointDriver for MockCudaCheckpointDriver {
    fn uses_job_file_ipc(&self) -> bool {
        self.job_file_ipc_mode
    }

    fn lock_process(&mut self, tgid: u32, _timeout: Duration) -> Result<(), CudaDriverError> {
        self.lock_call_count += 1;
        if self.fail_lock_timeout_tgid == Some(tgid) {
            return Err(CudaDriverError::LockTimeout { tgid });
        }
        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::LockFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if proc_entry.state != MockCudaProcessState::Running {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Running",
            });
        }
        proc_entry.state = MockCudaProcessState::Locked;
        Ok(())
    }

    fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        self.unlock_call_count += 1;
        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if !matches!(
            proc_entry.state,
            MockCudaProcessState::Locked | MockCudaProcessState::Restored
        ) {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Locked or Restored",
            });
        }
        proc_entry.state = MockCudaProcessState::Running;
        Ok(())
    }

    fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError> {
        Ok(self.processes.get(&tgid).and_then(|p| p.restore_thread_tid))
    }

    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<CheckpointArtifact, CudaDriverError> {
        self.checkpoint_call_count += 1;
        self.checkpoint_sequence.push(tgid);

        if let Some(fault) = self.inject_fault_during_checkpoint
            && fault.tgid == tgid
        {
            self.inject_fault_during_checkpoint = None;
            process_ctrl.report_device_mapping_fault(fault);
        }

        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if proc_entry.state != MockCudaProcessState::Locked {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Locked",
            });
        }

        let vram_len = proc_entry.vram_bytes.len() as u64;
        let gpu_uuid = proc_entry.gpu_uuid;

        match mode {
            CheckpointStorageMode::GuestRam => {
                process_ctrl
                    .allocate_guest_anonymous_ram(vram_len)
                    .map_err(|e| match e {
                        SnapshotError::OutOfMemory {
                            requested,
                            available,
                        } => CudaDriverError::OutOfMemory {
                            tgid,
                            requested,
                            available,
                        },
                        other => CudaDriverError::OperationFailed {
                            tgid,
                            reason: other.to_string(),
                        },
                    })?;

                // Encode `gpu_uuid || vram_bytes` into opaque artifact bytes.
                let mut opaque = Vec::with_capacity(16 + proc_entry.vram_bytes.len());
                opaque.extend_from_slice(gpu_uuid.as_bytes());
                opaque.extend_from_slice(&proc_entry.vram_bytes);

                proc_entry.state = MockCudaProcessState::Checkpointed;
                Ok(CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes: opaque,
                    guest_ram_bytes: vram_len,
                    custom_extents: Vec::new(),
                })
            }
            CheckpointStorageMode::CustomStorage => {
                let sink = custom_sink.ok_or_else(|| {
                    CudaDriverError::StorageError("missing CustomStorageSink".into())
                })?;
                let ext_ref = sink
                    .write_gpu_extent(tgid, gpu_uuid, &proc_entry.vram_bytes)
                    .map_err(|e| CudaDriverError::StorageError(e.to_string()))?;

                // Opaque bytes hold only tiny driver metadata (UUID); bulk VRAM lives in extent ref.
                proc_entry.state = MockCudaProcessState::Checkpointed;
                Ok(CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes: gpu_uuid.as_bytes().to_vec(),
                    guest_ram_bytes: 0,
                    custom_extents: vec![ext_ref],
                })
            }
        }
    }

    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        artifact: &CheckpointArtifact,
        remapping: &DeviceRemapping,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<(), CudaDriverError> {
        self.restore_call_count += 1;

        if let Some(fault) = self.inject_fault_during_restore
            && fault.tgid == tgid
        {
            self.inject_fault_during_restore = None;
            process_ctrl.report_device_mapping_fault(fault);
        }

        if artifact.opaque_driver_bytes.len() < 16 {
            return Err(CudaDriverError::OperationFailed {
                tgid,
                reason: "corrupted checkpoint artifact".into(),
            });
        }
        let mut old_uuid_bytes = [0u8; 16];
        old_uuid_bytes.copy_from_slice(&artifact.opaque_driver_bytes[0..16]);
        let old_uuid = GpuUuid(old_uuid_bytes);
        let new_uuid =
            remapping
                .map_uuid(old_uuid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: format!("missing UUID remapping for {old_uuid}"),
                })?;

        let vram_bytes = if !artifact.custom_extents.is_empty() {
            let sink = custom_sink.ok_or_else(|| {
                CudaDriverError::StorageError("missing CustomStorageSink for restore".into())
            })?;
            let mut restored = Vec::new();
            for ext_ref in &artifact.custom_extents {
                let chunk = sink
                    .read_gpu_extent(ext_ref)
                    .map_err(|e| CudaDriverError::StorageError(e.to_string()))?;
                restored.extend_from_slice(&chunk);
            }
            restored
        } else {
            artifact.opaque_driver_bytes[16..].to_vec()
        };

        let existing_restore_tid = self.processes.get(&tgid).and_then(|p| p.restore_thread_tid);
        self.processes.insert(
            tgid,
            MockCudaProcess {
                state: MockCudaProcessState::Restored,
                gpu_uuid: new_uuid,
                vram_bytes,
                restore_thread_tid: existing_restore_tid,
            },
        );
        self.applied_remappings.push((tgid, old_uuid, new_uuid));
        Ok(())
    }
}

/// In-memory [`CustomStorageSink`] generating content-addressed SHA-256 [`BlobId`]s
/// with [`BlobClass::Data`] and zero external crate dependencies.
#[derive(Clone, Debug)]
pub struct InMemoryCustomStorageSink {
    next_backing_id: u64,
    helper_overhead_bytes: u64,
    blobs: BTreeMap<BlobId, Vec<u8>>,
}

impl Default for InMemoryCustomStorageSink {
    fn default() -> Self {
        Self::new(64 * 1024 * 1024)
    }
}

impl InMemoryCustomStorageSink {
    pub fn new(helper_overhead_bytes: u64) -> Self {
        Self {
            next_backing_id: 1,
            helper_overhead_bytes,
            blobs: BTreeMap::new(),
        }
    }

    pub fn stored_blob_count(&self) -> usize {
        self.blobs.len()
    }

    pub fn total_stored_bytes(&self) -> u64 {
        self.blobs.values().map(|v| v.len() as u64).sum()
    }
}

impl CustomStorageSink for InMemoryCustomStorageSink {
    fn write_gpu_extent(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        data: &[u8],
    ) -> Result<GpuExtentRef, SnapshotError> {
        let digest = sha256_pure(data);
        let blob_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            digest,
        );
        let backing_id = self.next_backing_id;
        self.next_backing_id += 1;
        self.blobs.entry(blob_id).or_insert_with(|| data.to_vec());

        Ok(GpuExtentRef {
            blob_id,
            extent: ExtentRun {
                region: RegionId(backing_id),
                offset: 0,
                len: data.len() as u64,
            },
            gpu_uuid,
            tgid,
            byte_len: data.len() as u64,
        })
    }

    fn read_gpu_extent(&self, extent_ref: &GpuExtentRef) -> Result<Vec<u8>, SnapshotError> {
        self.blobs.get(&extent_ref.blob_id).cloned().ok_or_else(|| {
            SnapshotError::Driver(CudaDriverError::StorageError(
                "GPU checkpoint blob missing from custom storage sink".into(),
            ))
        })
    }

    fn helper_context_overhead_bytes(&self) -> u64 {
        self.helper_overhead_bytes
    }
}

/// Minimal FIPS 180-4 SHA-256 in pure safe Rust for content-addressed GPU extent blobs.
fn sha256_pure(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_sha256_matches_standard_vector() {
        let digest = sha256_pure(b"abc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(digest, expected);
    }
}
