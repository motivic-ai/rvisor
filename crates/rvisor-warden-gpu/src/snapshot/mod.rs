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

mod mock;
mod rollback;
mod wire;

pub use mock::{
    InMemoryCustomStorageSink, MockCudaCheckpointDriver, MockCudaProcessState,
    MockSandboxProcessControl,
};
pub use rollback::{InPlaceRollbackReport, RollbackTarget};
pub use wire::{GPU_SNAPSHOT_MAGIC, GPU_SNAPSHOT_VERSION, GpuSnapshotImage};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use rvisor_kernel_core::ExtentRun;
use rvisor_protocol::BlobId;

use crate::nvidia::{AssignedGpu, GpuUuid, NvidiaError, NvidiaProxy};
use crate::object_tree::{NonCheckpointableReason, RmObjectTree, RmObjectTreeSnapshot};
use crate::passthrough::{BrokerTransport, GuestFd, PassthroughError};
use crate::pinned::{ExtentMemoryOps, PinnedError, PinnedExtentTracker};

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

    /// Tear down any active CUDA checkpoint/lock state for `tgid` prior to an
    /// in-place rollback under the same warden process.
    ///
    /// Implementations that hold checkpoint lock or driver state for `tgid` should
    /// release/discard it cleanly so broker FD teardown and target restore (or
    /// clean non-GPU reset) can proceed without orphaned locks. The default
    /// implementation is a no-op for drivers that do not track per-process state.
    fn teardown_process(&mut self, _tgid: u32) -> Result<(), CudaDriverError> {
        Ok(())
    }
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
