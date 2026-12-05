//! NVIDIA virtualized GPU proxy, enumeration filtering, MIG isolation,
//! UVM initialization rewrite, and snapshot gate.
//!
//! Responsibilities:
//! - Renumbers assigned host GPUs strictly from `0..N` in guest-visible minors,
//!   device instances, and virtual GPU IDs, hiding all unassigned host GPUs.
//! - Filters enumeration ioctls (`NV_ESC_CARD_INFO`,
//!   `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`, `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2`,
//!   UUID queries, MIG partition queries) so `nvidia-smi` and CUDA observe only
//!   the sandbox's assigned GPU(s) or MIG compute instance.
//! - Enforces capability-segmented ioctl allowlists (`Compute`, `Utility`,
//!   `Graphics`, `Video`, `Mig`) plus the 1 MiB parameter block cap (refusing
//!   oversized debug controls).
//! - Forces `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` on `/dev/nvidia-uvm`
//!   initialization and tracks UVM allocations for pre-checkpoint refusal.
//! - Implements the [`SnapshotGate`] (`GateState`), armed ONLY after all CUDA
//!   process locks succeed, holding state-creating guest ioctls while allowing
//!   checkpoint helper calls through cleanly.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use crate::abi::{
    AbiError, ClassId, DriverAbi, DriverVersion, IoctlSpec, RmAllocSpec, RmControlSpec,
    UvmIoctlSpec,
};
use crate::object_tree::{
    CascadeFreeReport, NonCheckpointableReason, RmClientHandle, RmObjectTree, RmObjectTreeSnapshot,
};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityIoctlFilter, CapabilityMask, GuestFd, GuestFdTable,
    GuestMemory, PassthroughDevice, PassthroughError, PassthroughFd, VirtualDeviceKind,
    identity_fd_table,
};
use crate::pinned::PinnedExtentTracker;

mod controls;
mod gate;
mod mock;
mod os_desc;
mod policy;
mod rm_alloc;
mod rollback;
mod staged;
#[cfg(test)]
mod tests;
mod translator;
mod types;
mod upgrade;
mod uvm;

pub use gate::{GateOperationGuard, GateState, SnapshotGate};
pub use mock::{DriverByteAuditHook, MockNvidiaBroker, RecordedBrokerIoctl};
pub use policy::{capability_mask_to_driver_caps, driver_caps_to_capability_mask};
pub use rollback::{ActiveCudaContextSummary, RollbackResetReport};
pub use types::{
    AssignedGpu, DeniedCall, GpuUuid, HostGpuConfig, IoctlCaller, MAX_DENIED_KINDS,
    MAX_GPU_ALLOC_BYTES, MigSliceAssignment, NV_CLASS_COMPUTE_CONTEXT, NV_CLASS_DEVICE_MEMORY,
    NV_CLASS_GRAPHICS_CONTEXT, NV_CLASS_HOST_PINNED_MEMORY, NV_CLASS_IMEX_SESSION,
    NV_CLASS_MIG_PARTITION_REF, NV_CLASS_MULTICAST_OBJECT, NV_CLASS_SHAREABLE_EXPORT,
    NV_CLASS_VIDEO_CONTEXT, NV_CTRL_CMD_CHECKPOINT_LOCK, NV_CTRL_CMD_CHECKPOINT_RESTORE,
    NV_CTRL_CMD_CHECKPOINT_SAVE, NV_CTRL_CMD_CHECKPOINT_UNLOCK, NV_ESC_ATTACH_GPUS_TO_FD,
    NV_ESC_CARD_INFO, NV_ESC_CHECK_VERSION_STR, NV_ESC_REGISTER_FD, NV_ESC_RM_ALLOC,
    NV_ESC_RM_ALLOC_MEMORY, NV_ESC_RM_CONTROL, NV_ESC_RM_DUP_OBJECT, NV_ESC_RM_FREE,
    NV_MAX_DEVICES, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
    NV0000_CTRL_CMD_GPU_GET_PROBED_IDS, NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
    NV0000_CTRL_CMD_NVD_GET_DUMP, NV0000_CTRL_GPU_INVALID_ID, NV01_DEVICE_0, NV01_ROOT_CLIENT,
    NV20_SUBDEVICE_0, NV0080_CTRL_CMD_BSP_GET_CAPS, NV2080_CTRL_CMD_GPU_GET_PARTITIONS,
    NV2080_CTRL_CMD_GR_GET_INFO, Nv0000GpuIdInfoV2, Nv0000GpuUuidParams, NvCardInfoEntry,
    NvMigPartitionEntry, NvRmAllocParams, NvRmControlHeader, NvRmFreeParams, NvidiaError,
    PciLocation, UVM_ALLOC_MANAGED, UVM_DEINITIALIZE, UVM_FREE_MANAGED,
    UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, UVM_INITIALIZE, UVM_REGISTER_GPU,
    UvmInitializeParams, UvmManagedAllocParams, VIRTUAL_GPU_ID_BASE,
};
pub use upgrade::{NvidiaUpgradeState, OsDescPinUpgradeEntry};

use policy::{
    build_nvidia_ioctl_filter, extract_frontend_nr, is_state_creating_ioctl,
    is_untranslated_topology_or_isolation_rm_control, map_abi_error,
};
use translator::NvidiaTranslator;

// ---------------------------------------------------------------------------
// NVIDIA Proxy
// ---------------------------------------------------------------------------

/// Capability-segmented NVIDIA proxy wrapping [`PassthroughDevice`],
/// [`RmObjectTree`], virtualized GPU/MIG assignments, optional Clang-generated
/// [`DriverAbi`] version tables, and [`SnapshotGate`].
pub struct NvidiaProxy<B: BrokerTransport> {
    passthrough: PassthroughDevice<B>,
    assigned_gpus: Vec<AssignedGpu>,
    capabilities: CapabilityMask,
    driver_abi: Option<DriverAbi>,
    filter: CapabilityIoctlFilter,
    object_tree: RwLock<RmObjectTree>,
    gate: SnapshotGate,
    uvm_initialized_with_sharing: AtomicBool,
    /// UVM fds whose sharing mode exists only because the proxy forced it.
    uvm_sharing_added: Mutex<BTreeSet<GuestFd>>,
    /// Broker-side directory holding the host nodes (`/dev`).
    dev_dir: String,
    /// Host device instance per virtual GPU index, as the driver last reported it.
    device_instances: Mutex<BTreeMap<u32, u32>>,
    denied: Mutex<BTreeMap<DeniedCall, u64>>,
    /// Length of the mapping a frontend fd was readied for (gVisor `mmapLength`).
    /// `None` while the call that readies it is in flight.
    mmap_contexts: Mutex<BTreeMap<GuestFd, Option<u64>>>,
    os_desc: Mutex<os_desc::OsDescriptors>,
    /// Guest extents drivers hold pinned.
    pinned: Mutex<PinnedExtentTracker>,
    /// The descriptor each root client was allocated through, which owns it in the driver.
    client_fds: Mutex<BTreeMap<u32, BrokerFdId>>,
    uvm_mappings: Mutex<BTreeMap<u64, (GuestFd, u64)>>,
    next_uvm_mapping_id: AtomicU64,
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Construct a new NVIDIA proxy, strictly renumbering assigned host GPUs
    /// from `0..N` in guest-visible minors, device instances, and virtual GPU IDs
    /// (capped at [`NV_MAX_DEVICES`] matching the NVIDIA ioctl wire table limit).
    pub fn new(broker: B, host_gpus: Vec<HostGpuConfig>, capabilities: CapabilityMask) -> Self {
        Self::build(broker, host_gpus, capabilities, None)
    }

    /// Construct a new NVIDIA proxy wired to the Clang-generated [`DriverAbi`]
    /// table for `version` (`550.54.15`–`620.70.10`).
    ///
    /// Enforces generated capability segmentation, version-specific command
    /// allowlists, unbounded debug-control denials, and per-command payload
    /// size caps in addition to GPU/MIG virtualization and TOCTOU isolation.
    pub fn with_driver_version(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        version: DriverVersion,
        allow_unqualified: bool,
    ) -> Result<Self, AbiError> {
        let abi = DriverAbi::for_version(version, allow_unqualified)?;
        Ok(Self::build(broker, host_gpus, capabilities, Some(abi)))
    }

    /// Parse `version_str` (e.g. `"580.196.11"` or `"620.70.10"`) and construct
    /// an ABI-wired [`NvidiaProxy`].
    pub fn with_driver_version_str(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        version_str: &str,
        allow_unqualified: bool,
    ) -> Result<Self, AbiError> {
        let version = DriverVersion::parse(version_str)?;
        Self::with_driver_version(broker, host_gpus, capabilities, version, allow_unqualified)
    }

    /// Construct an NVIDIA proxy wired to a pre-resolved [`DriverAbi`].
    pub fn with_driver_abi(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        driver_abi: DriverAbi,
    ) -> Self {
        Self::build(broker, host_gpus, capabilities, Some(driver_abi))
    }

    fn build(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        driver_abi: Option<DriverAbi>,
    ) -> Self {
        let assigned_gpus: Vec<AssignedGpu> = host_gpus
            .into_iter()
            .take(NV_MAX_DEVICES)
            .enumerate()
            .map(|(idx, cfg)| {
                let v_idx = idx as u32;
                AssignedGpu {
                    virtual_index: v_idx,
                    virtual_gpu_id: VIRTUAL_GPU_ID_BASE + v_idx,
                    host_minor: cfg.host_minor,
                    host_gpu_id: cfg.host_gpu_id,
                    pci_domain: cfg.pci_domain,
                    pci_bus: cfg.pci_bus,
                    pci_slot: cfg.pci_slot,
                    pci_function: cfg.pci_function,
                    pci_vendor_id: cfg.pci_vendor_id,
                    pci_device_id: cfg.pci_device_id,
                    model_name: cfg.model_name,
                    driver_version: cfg.driver_version,
                    host_uuid: cfg.uuid,
                    total_vram_bytes: cfg.total_vram_bytes,
                    mig_slice: cfg.mig_slice,
                    guest_uuid: cfg.guest_uuid.unwrap_or(cfg.uuid),
                    guest_pci: cfg.guest_pci,
                }
            })
            .collect();

        let filter = build_nvidia_ioctl_filter();
        Self {
            passthrough: PassthroughDevice::new(broker),
            assigned_gpus,
            capabilities,
            driver_abi,
            filter,
            object_tree: RwLock::new(RmObjectTree::new()),
            gate: SnapshotGate::new(),
            uvm_initialized_with_sharing: AtomicBool::new(false),
            uvm_sharing_added: Mutex::new(BTreeSet::new()),
            dev_dir: "/dev".into(),
            device_instances: Mutex::new(BTreeMap::new()),
            denied: Mutex::new(BTreeMap::new()),
            mmap_contexts: Mutex::new(BTreeMap::new()),
            os_desc: Mutex::new(os_desc::OsDescriptors::default()),
            pinned: Mutex::new(PinnedExtentTracker::new()),
            client_fds: Mutex::new(BTreeMap::new()),
            uvm_mappings: Mutex::new(BTreeMap::new()),
            next_uvm_mapping_id: AtomicU64::new(1),
        }
    }

    /// Open the host nodes under `dir` instead of `/dev` (paths as the broker sees them).
    pub fn with_dev_dir(mut self, dir: impl Into<String>) -> Self {
        self.dev_dir = dir.into();
        self
    }

    /// Length of the mapping `NV_ESC_RM_MAP_MEMORY` (or a mapped `NV01_MEMORY_SYSTEM`
    /// allocation) readied `fd` for, if any.
    pub fn mmap_length(&self, fd: GuestFd) -> Option<u64> {
        let contexts = self.mmap_contexts.lock().unwrap_or_else(|e| e.into_inner());
        contexts.get(&fd).copied().flatten()
    }

    fn client_fd(&self, client: u32) -> Option<BrokerFdId> {
        let fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.get(&client).copied()
    }

    fn forget_client_fd(&self, client: u32) {
        let mut fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.remove(&client);
    }

    /// Every call refused so far, with how often.
    pub fn denied_calls(&self) -> Vec<(DeniedCall, u64)> {
        let denied = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        denied.iter().map(|(&k, &n)| (k, n)).collect()
    }

    fn record_denied(&self, call: DeniedCall) {
        let mut denied = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        let full = denied.len() >= MAX_DENIED_KINDS && !denied.contains_key(&call);
        *denied
            .entry(if full { DeniedCall::Other } else { call })
            .or_default() += 1;
    }

    /// Return the resolved generated [`DriverAbi`] if this proxy was configured
    /// with a driver version.
    pub const fn driver_abi(&self) -> Option<DriverAbi> {
        self.driver_abi
    }

    /// Parameter block length of UVM ioctl `cmd` (UVM requests carry no `_IOC_SIZE`).
    pub fn uvm_param_len(&self, cmd: u64) -> Option<usize> {
        if let Some(abi) = self.driver_abi {
            let spec = abi.uvm_ioctl(u32::try_from(cmd).ok()?)?;
            return Some(spec.max_payload as usize);
        }
        match cmd {
            UVM_INITIALIZE => Some(UvmInitializeParams::WIRE_LEN),
            UVM_DEINITIALIZE => Some(0),
            UVM_REGISTER_GPU => Some(16),
            UVM_ALLOC_MANAGED | UVM_FREE_MANAGED => Some(UvmManagedAllocParams::WIRE_LEN),
            _ => None,
        }
    }

    /// Validate a frontend escape against the attached [`DriverAbi`] (if any).
    pub fn check_abi_frontend_ioctl(
        &self,
        nr: u32,
        payload_size: u32,
    ) -> Result<Option<&'static IoctlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_frontend_ioctl(nr, caps, payload_size).map(Some)
    }

    /// Validate an RM control command against the attached [`DriverAbi`] (if any).
    pub fn check_abi_rm_control(
        &self,
        cmd: u32,
        payload_size: u32,
    ) -> Result<Option<&'static RmControlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_rm_control(cmd, caps, payload_size).map(Some)
    }

    /// Validate an RM allocation class against the attached [`DriverAbi`] (if any).
    pub fn check_abi_rm_alloc(
        &self,
        class_id: ClassId,
        payload_size: u32,
    ) -> Result<Option<&'static RmAllocSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_rm_alloc(class_id, caps, payload_size).map(Some)
    }

    /// Validate a UVM ioctl against the attached [`DriverAbi`] (if any).
    pub fn check_abi_uvm_ioctl(
        &self,
        cmd: u32,
        payload_size: u32,
    ) -> Result<Option<&'static UvmIoctlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_uvm_ioctl(cmd, caps, payload_size).map(Some)
    }

    /// Return the assigned GPUs with guest-visible `virtual_index` strictly `0..N`.
    pub fn assigned_gpus(&self) -> &[AssignedGpu] {
        &self.assigned_gpus
    }

    /// Return the enabled sandbox capability bitmask.
    pub const fn capabilities(&self) -> CapabilityMask {
        self.capabilities
    }

    /// Access the underlying [`PassthroughDevice`].
    pub fn passthrough(&self) -> &PassthroughDevice<B> {
        &self.passthrough
    }

    /// Access the [`SnapshotGate`].
    pub fn gate(&self) -> &SnapshotGate {
        &self.gate
    }

    /// Returns `true` if `/dev/nvidia-uvm` was initialized with multi-process sharing mode.
    pub fn uvm_initialized_with_sharing(&self) -> bool {
        self.uvm_initialized_with_sharing.load(Ordering::Acquire)
    }

    /// Returns `true` if any assigned GPU is a MIG slice.
    pub fn has_mig_assignment(&self) -> bool {
        self.assigned_gpus.iter().any(|g| g.mig_slice.is_some())
    }

    /// Run a read closure against the RM object tree.
    pub fn with_object_tree<R>(&self, f: impl FnOnce(&RmObjectTree) -> R) -> R {
        let guard = self.object_tree.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// Run a write closure against the RM object tree.
    pub fn with_object_tree_mut<R>(&self, f: impl FnOnce(&mut RmObjectTree) -> R) -> R {
        let mut guard = self.object_tree.write().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Snapshot the current RM object tree.
    pub fn snapshot_object_tree(&self) -> RmObjectTreeSnapshot {
        self.with_object_tree(|t| t.snapshot_state())
    }

    /// Total tracked GPU device VRAM bytes across all RM clients.
    pub fn total_device_vram_bytes(&self) -> u64 {
        self.with_object_tree(|t| t.total_device_vram_bytes())
    }

    /// Combined tracked GPU device VRAM and UVM bytes across all RM clients.
    pub fn tracked_gpu_bytes(&self) -> u64 {
        self.with_object_tree(|t| t.total_tracked_gpu_bytes())
    }

    /// Arm the snapshot gate AFTER all CUDA process locks have succeeded.
    pub fn arm_gate_after_locks(&self, locks_acquired: bool) -> Result<(), NvidiaError> {
        self.gate.arm_after_locks(locks_acquired)
    }

    /// Open the snapshot gate after checkpoint/restore or refusal cleanup.
    pub fn open_gate(&self) {
        self.gate.open();
    }

    /// Trigger an urgent lease-deadline fence across both the snapshot gate and
    /// in-flight broker ioctl tracker.
    pub fn trigger_lease_fence(&self) {
        self.gate.fence();
        self.passthrough.in_flight_tracker().trigger_lease_fence();
    }

    /// Permanently fence the killed sandbox's snapshot gate and in-flight tracker,
    /// then abandon its transport. The gpuio transport interrupts outstanding broker
    /// calls. Clearing a lease or upgrade fence cannot reactivate this proxy.
    pub fn abandon_broker(&self) {
        self.gate.set_fence(true);
        self.passthrough.abandon_broker();
    }

    /// Explicitly clear a previous lease-deadline fence after control-plane confirmation.
    pub fn clear_lease_fence(&self) {
        self.passthrough.in_flight_tracker().clear_fence();
        self.gate.clear_fence();
    }

    /// Check whether this GPU proxy's current state is eligible for GPU checkpointing.
    ///
    /// Inspects the RM object tree (UVM, graphics, video, MIG refs, IMEX,
    /// shareable exports, multicast, misc non-restorable), MIG slice assignment,
    /// open non-savable device FDs, and `/dev/nvidia-uvm` mappings (including any
    /// UVM descriptor whose pre-upgrade mappings are no longer tracked).
    pub fn check_checkpointable(&self) -> Result<(), Vec<NonCheckpointableReason>> {
        let mut blockers = Vec::new();
        if let Err(obj_blockers) = self.with_object_tree(|t| t.check_checkpointable()) {
            blockers.extend(obj_blockers);
        }
        for gpu in &self.assigned_gpus {
            if let Some(mig) = &gpu.mig_slice {
                blockers.push(NonCheckpointableReason::MigSliceAssigned {
                    virtual_gpu_index: gpu.virtual_index,
                    gi_id: mig.gi_id,
                    ci_id: mig.ci_id,
                });
            }
        }
        let mut untracked_uvm_fds = BTreeSet::new();
        for fd in self.passthrough.open_fds() {
            if fd.non_savable {
                blockers.push(NonCheckpointableReason::NonSavableDeviceFd {
                    guest_fd: fd.guest_fd,
                });
            }
            if fd.uvm_mappings_untracked {
                untracked_uvm_fds.insert(fd.guest_fd);
                blockers.push(NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                    guest_fd: fd.guest_fd,
                });
            }
        }
        // Plain CUDA on driver 615.71.09 maps one 2 MiB range per `/dev/nvidia-uvm` descriptor;
        // this check protects an honest process from breaking its own context, not the host from the guest.
        const PLAIN_UVM_MAP_BYTES: u64 = 2 << 20;
        let mut uvm_by_fd: BTreeMap<GuestFd, (usize, u64)> = BTreeMap::new();
        for &(fd, len) in self
            .uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            let entry = uvm_by_fd.entry(fd).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(len);
        }
        for (guest_fd, (count, bytes)) in uvm_by_fd {
            if !untracked_uvm_fds.contains(&guest_fd)
                && !(count == 1 && bytes == PLAIN_UVM_MAP_BYTES)
            {
                blockers.push(NonCheckpointableReason::UvmMappings {
                    guest_fd,
                    count,
                    bytes,
                });
            }
        }
        if blockers.is_empty() {
            Ok(())
        } else {
            Err(blockers)
        }
    }

    pub(crate) fn record_uvm_mapping(&self, fd: GuestFd, len: u64) -> u64 {
        let id = self.next_uvm_mapping_id.fetch_add(1, Ordering::Relaxed);
        self.uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (fd, len));
        id
    }

    pub(crate) fn remove_uvm_mapping(&self, id: u64) {
        self.uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Open `/dev/nvidiactl` (gated while snapshot gate is armed).
    pub fn open_ctl(&self, flags: u32) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            &format!("{}/nvidiactl", self.dev_dir),
            VirtualDeviceKind::NvidiaCtl,
            255,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open virtual GPU device `/dev/nvidia<virtual_minor>` (strictly `0..N`, gated while armed).
    ///
    /// Translates `virtual_minor` to the assigned `host_minor` inside the broker.
    /// Attempting to open an unassigned minor fails with [`PassthroughError::DeviceNotAssigned`].
    pub fn open_gpu(
        &self,
        virtual_minor: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        let assigned = self
            .assigned_gpus
            .get(virtual_minor as usize)
            .ok_or_else(|| {
                PassthroughError::DeviceNotAssigned(format!("/dev/nvidia{virtual_minor}"))
            })?;
        self.passthrough.open_device_node(
            &format!("{}/nvidia{}", self.dev_dir, assigned.host_minor),
            VirtualDeviceKind::NvidiaGpu { virtual_minor },
            virtual_minor,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open `/dev/nvidia-uvm` (gated while snapshot gate is armed).
    pub fn open_uvm(&self, flags: u32) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            &format!("{}/nvidia-uvm", self.dev_dir),
            VirtualDeviceKind::NvidiaUvm,
            0,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open a MIG capability node `/dev/nvidia-caps/nvidia-cap<cap_minor>` (gated while armed).
    ///
    /// Allowed ONLY when `MIG` capability is enabled AND `cap_minor` matches one
    /// of this sandbox's assigned MIG GI/CI capability minors.
    pub fn open_mig_cap(
        &self,
        cap_minor: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        if !self.capabilities.contains(CapabilityMask::MIG) {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "/dev/nvidia-caps/nvidia-cap{cap_minor} (MIG capability disabled)"
            )));
        }
        if cap_minor == 0 {
            return Err(PassthroughError::DeviceNotAssigned(
                "/dev/nvidia-caps/nvidia-cap0".into(),
            ));
        }
        let allowed = self.assigned_gpus.iter().any(|g| {
            g.mig_slice
                .as_ref()
                .is_some_and(|m| m.gi_cap_minor == cap_minor || m.ci_cap_minor == cap_minor)
        });
        if !allowed {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "/dev/nvidia-caps/nvidia-cap{cap_minor}"
            )));
        }
        let host_path = format!("{}/nvidia-caps/nvidia-cap{cap_minor}", self.dev_dir);
        self.passthrough.open_device_node(
            &host_path,
            VirtualDeviceKind::NvidiaCaps { cap_minor },
            cap_minor,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open an explicit non-savable custom device descriptor (gated while armed).
    pub fn open_non_savable_device(
        &self,
        host_path: &str,
        kind_id: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            host_path,
            VirtualDeviceKind::Custom {
                kind_id,
                virtual_minor: 0,
            },
            0,
            self.capabilities,
            flags,
            true,
        )
    }

    /// Close a guest GPU FD.
    pub fn close_fd(&self, guest_fd: GuestFd) -> Result<PassthroughFd, PassthroughError> {
        if self.passthrough.role() != crate::passthrough::BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation("close_fd"));
        }
        let _in_flight = self.passthrough.in_flight_tracker().enter()?;
        let closed = self.passthrough.close_fd(guest_fd)?;
        // The driver freed the clients this descriptor owned, and all under them.
        let clients: Vec<u32> = {
            let mut fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
            let owned = fds.iter().filter(|(_, fd)| **fd == closed.broker_fd);
            let clients: Vec<u32> = owned.map(|(c, _)| *c).collect();
            fds.retain(|_, fd| *fd != closed.broker_fd);
            clients
        };
        for client in clients {
            if let Ok(report) = self.with_object_tree_mut(|t| t.free_client(RmClientHandle(client)))
            {
                self.release_os_descriptors(&report);
            }
        }
        self.uvm_sharing_added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&guest_fd);
        self.mmap_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&guest_fd);
        Ok(closed)
    }

    /// Free an RM client and return its [`CascadeFreeReport`] for deferred cleanup.
    pub fn free_rm_client(
        &self,
        client: RmClientHandle,
    ) -> Result<CascadeFreeReport, crate::object_tree::ObjectTreeError> {
        let report = self.with_object_tree_mut(|t| t.free_client(client))?;
        self.forget_client_fd(client.0);
        self.release_os_descriptors(&report);
        Ok(report)
    }

    /// Execute an NVIDIA ioctl through the [`SnapshotGate`] and TOCTOU-immune
    /// [`PassthroughDevice::dispatch_ioctl`] pipeline, resolving descriptors embedded in
    /// ioctl structs as [`GuestFd`] numbers ([`identity_fd_table`]).
    pub fn ioctl<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
    ) -> Result<i32, PassthroughError> {
        self.ioctl_with_fds(
            caller,
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            &identity_fd_table,
        )
    }

    /// [`Self::ioctl`] with `fds` resolving descriptor numbers embedded in ioctl structs
    /// (`ctl_fd`, `rmCtrlFd`, event and mapping fds) in the calling task's table.
    #[allow(clippy::too_many_arguments)]
    pub fn ioctl_with_fds<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32, PassthroughError> {
        if self.passthrough.role() != crate::passthrough::BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation("ioctl"));
        }
        let res = self.ioctl_inner(
            caller,
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            fds,
        );
        if self.driver_abi.is_some()
            && let Err(PassthroughError::IoctlDenied { .. }) = res
        {
            match self
                .passthrough
                .lookup_fd(guest_fd)
                .map(|fd| fd.device_kind)
            {
                Some(VirtualDeviceKind::NvidiaUvm) => {
                    self.record_denied(DeniedCall::Uvm(request as u32));
                }
                Some(VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. }) => {
                    let nr = extract_frontend_nr(request).unwrap_or(u32::MAX);
                    self.record_denied(DeniedCall::Frontend(nr));
                }
                _ => {}
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn ioctl_inner<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32, PassthroughError> {
        let entry = self.passthrough.lookup_fd(guest_fd);
        let device_kind = entry.as_ref().map(|fd| fd.device_kind);
        let is_uvm_fd = matches!(device_kind, Some(VirtualDeviceKind::NvidiaUvm));
        let is_frontend_fd = matches!(
            device_kind,
            Some(VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. })
        );
        // The driver copies `_IOC_SIZE` bytes, so a different `param_len` would let a block
        // be translated under one layout and executed under another (gVisor `frontendIoctlCmd`).
        let ioc_size = ((request >> 16) & 0x3FFF) as usize;
        if self.driver_abi.is_some() && is_frontend_fd && request > 0xFF && ioc_size != param_len {
            return Err(PassthroughError::ValidationFailed(format!(
                "ioctl 0x{request:x}: _IOC_SIZE {ioc_size} != parameter size {param_len}"
            )));
        }
        if caller == IoctlCaller::Guest
            && is_frontend_fd
            && extract_frontend_nr(request) == Some(crate::abi::constants::NV_ESC_IOCTL_XFER_CMD)
        {
            let (inner, addr, len) =
                self.unwrap_xfer(request, guest_param_addr, param_len, guest_mem)?;
            return self.ioctl_inner(caller, guest_fd, inner, addr, len, guest_mem, fds);
        }

        // Scope CheckpointHelper bypass strictly to RM control commands on
        // non-UVM frontend FDs (both bare `NV_ESC_RM_CONTROL` and Linux
        // `_IOWR('F', NV_ESC_RM_CONTROL, ...)`). `translate_in` further
        // verifies the sub-command is an allowlisted checkpoint control.
        let helper_bypass = caller == IoctlCaller::CheckpointHelper
            && !is_uvm_fd
            && extract_frontend_nr(request) == Some(crate::abi::constants::NV_ESC_RM_CONTROL);
        if caller == IoctlCaller::CheckpointHelper && !helper_bypass {
            return Err(PassthroughError::IoctlDenied {
                request,
                required: CapabilityMask::COMPUTE,
            });
        }
        let creates_state = is_state_creating_ioctl(request, device_kind);
        let _gate_guard = self.gate.enter_operation(helper_bypass, creates_state)?;
        let _in_flight = self.passthrough.in_flight_tracker().enter()?;

        if caller == IoctlCaller::Guest
            && let Some(fd) = &entry
            && let Some(res) =
                self.staged_ioctl(fd, request, guest_param_addr, param_len, guest_mem, fds)
        {
            return res;
        }

        let mut translator = NvidiaTranslator::new(caller, self);

        self.passthrough.dispatch_ioctl(
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            &mut translator,
        )
    }

    fn find_by_virtual_gpu_id(&self, virtual_gpu_id: u32) -> Option<&AssignedGpu> {
        self.assigned_gpus
            .iter()
            .find(|g| g.virtual_gpu_id == virtual_gpu_id)
    }

    fn find_by_host_gpu_id(&self, host_gpu_id: u32) -> Option<&AssignedGpu> {
        self.assigned_gpus
            .iter()
            .find(|g| g.host_gpu_id == host_gpu_id)
    }
}
