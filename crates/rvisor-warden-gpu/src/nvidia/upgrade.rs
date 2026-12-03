//! Zero-downtime blue-green warden handover state for [`NvidiaProxy`].
//!
//! Captures every proxy-side table needed by a standby warden to take over an
//! active `rvisor-warden-gpuio` broker (`AttachStandby` -> `CommitActive` ->
//! `Detach`) without disconnecting `/dev/nvidia*` descriptors, unmapping
//! OS-descriptor transient mirrors, or running `cuda-checkpoint`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use rvisor_kernel_core::{ExtentRun, GuestRange, RegionId};

use crate::abi::{DriverAbi, DriverSupportStatus, DriverVersion};
use crate::object_tree::{
    RmClientHandle, RmObjectHandle, RmObjectKind, RmObjectSnapshotEntry, RmObjectTree,
    RmObjectTreeSnapshot,
};
use crate::passthrough::{
    BrokerFdId, BrokerRole, BrokerTransport, CapabilityMask, GuestFd, GuestPin,
    MAX_IOCTL_PARAM_BYTES, PassthroughDevice, PassthroughError, PassthroughFd, TransientMapId,
    VirtualDeviceKind,
};
use crate::pinned::{
    AddressSpaceId, PinId, PinnedExtent, PinnedExtentSnapshot, PinnedExtentTracker,
};

use super::os_desc::{OsDescPin, OsDescriptors};
use super::{
    AssignedGpu, GateState, GpuUuid, MigSliceAssignment, NV_MAX_DEVICES, NvidiaProxy, PciLocation,
    SnapshotGate, build_nvidia_ioctl_filter,
};

const UPGRADE_WIRE_MAGIC: &[u8; 8] = b"RVNVUPG\0";
const UPGRADE_WIRE_VERSION: u32 = 3;

const MAX_UPGRADE_FDS: usize = 65_536;
const MAX_UPGRADE_OBJECTS: usize = 1_048_576;
const MAX_UPGRADE_DEPS: usize = 65_536;
const MAX_UPGRADE_PINS: usize = 65_536;
const MAX_UPGRADE_OWNERS: usize = 65_536;
const MAX_UPGRADE_STR_BYTES: usize = 1024;

/// Live OS-descriptor pin metadata handed over to a standby warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OsDescPinUpgradeEntry {
    /// Primary pin ID in [`PinnedExtentSnapshot`] and [`RmObjectKind::HostPinnedMemory`].
    pub pin_id: PinId,
    /// Additional pin IDs for multi-extent OS-descriptor allocations (empty for single-extent).
    pub extra_pin_ids: Vec<PinId>,
    /// Broker-side transient mirror mapping ID that outlives Warden A's detach.
    pub mapping: TransientMapId,
    /// Every live `(client, object)` handle that keeps this pin alive
    /// (original allocation plus any `RM_DUP_OBJECT` duplicates).
    pub owners: Vec<(u32, u32)>,
}

/// Complete, self-contained [`NvidiaProxy`] state snapshot handed from Warden A
/// to Warden B during a zero-downtime `rvisor-warden-gpuio` `AttachStandby` ->
/// `CommitActive` -> `Detach` upgrade.
///
/// Diagnostic `denied` ioctl telemetry counters are intentionally reset to
/// empty on the new warden rather than transferred across upgrades.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaUpgradeState {
    pub assigned_gpus: Vec<AssignedGpu>,
    pub capabilities: CapabilityMask,
    pub driver_abi: Option<DriverAbi>,
    pub open_fds: Vec<PassthroughFd>,
    pub object_tree: RmObjectTreeSnapshot,
    pub uvm_initialized_with_sharing: bool,
    pub uvm_sharing_added: Vec<GuestFd>,
    pub dev_dir: String,
    pub device_instances: BTreeMap<u32, u32>,
    pub mmap_contexts: BTreeMap<GuestFd, u64>,
    pub client_fds: BTreeMap<u32, BrokerFdId>,
    pub pinned_extents: PinnedExtentSnapshot,
    pub os_desc_pins: Vec<OsDescPinUpgradeEntry>,
}

impl NvidiaUpgradeState {
    /// Encodes this upgrade state into a deterministic, self-delimiting binary
    /// buffer suitable for transfer across a pipe or Unix domain socket between
    /// Warden A and Warden B.
    pub fn encode(&self) -> Result<Vec<u8>, PassthroughError> {
        let mut enc = WireEncoder::default();
        enc.bytes(UPGRADE_WIRE_MAGIC);
        enc.u32(UPGRADE_WIRE_VERSION);

        if self.assigned_gpus.len() > NV_MAX_DEVICES {
            return Err(invalid_upgrade(format!(
                "assigned_gpus count {} exceeds NV_MAX_DEVICES ({NV_MAX_DEVICES})",
                self.assigned_gpus.len()
            )));
        }
        enc.len(self.assigned_gpus.len(), NV_MAX_DEVICES, "assigned_gpus")?;
        for gpu in &self.assigned_gpus {
            encode_assigned_gpu(&mut enc, gpu)?;
        }

        enc.u32(self.capabilities.0);

        match self.driver_abi {
            None => enc.u8(0),
            Some(abi) => {
                enc.u8(1);
                let v = abi.version();
                enc.u32(v.major);
                enc.u32(v.minor);
                enc.u32(v.patch);
                enc.bool(abi.status() == DriverSupportStatus::Unqualified);
            }
        }

        enc.len(self.open_fds.len(), MAX_UPGRADE_FDS, "open_fds")?;
        for fd in &self.open_fds {
            encode_passthrough_fd(&mut enc, fd);
        }

        encode_object_tree(&mut enc, &self.object_tree)?;

        enc.bool(self.uvm_initialized_with_sharing);

        enc.len(
            self.uvm_sharing_added.len(),
            MAX_UPGRADE_FDS,
            "uvm_sharing_added",
        )?;
        for &gfd in &self.uvm_sharing_added {
            enc.u32(gfd.0);
        }

        enc.len(
            self.device_instances.len(),
            NV_MAX_DEVICES,
            "device_instances",
        )?;
        for (&vidx, &inst) in &self.device_instances {
            enc.u32(vidx);
            enc.u32(inst);
        }

        enc.len(self.mmap_contexts.len(), MAX_UPGRADE_FDS, "mmap_contexts")?;
        for (&gfd, &len) in &self.mmap_contexts {
            enc.u32(gfd.0);
            enc.u64(len);
        }

        enc.len(self.client_fds.len(), MAX_UPGRADE_OBJECTS, "client_fds")?;
        for (&client, &bfd) in &self.client_fds {
            enc.u32(client);
            enc.u32(bfd.0);
        }

        encode_pinned_snapshot(&mut enc, &self.pinned_extents)?;

        enc.len(self.os_desc_pins.len(), MAX_UPGRADE_PINS, "os_desc_pins")?;
        for entry in &self.os_desc_pins {
            enc.u64(entry.pin_id.0);
            enc.len(
                entry.extra_pin_ids.len(),
                MAX_UPGRADE_PINS,
                "os_desc extra_pin_ids",
            )?;
            for &extra in &entry.extra_pin_ids {
                enc.u64(extra.0);
            }
            enc.u64(entry.mapping.0);
            enc.len(entry.owners.len(), MAX_UPGRADE_OWNERS, "os_desc owners")?;
            for &(client, obj) in &entry.owners {
                enc.u32(client);
                enc.u32(obj);
            }
        }

        enc.str(&self.dev_dir, "dev_dir")?;

        Ok(enc.buf)
    }

    /// Decodes a binary upgrade state produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, PassthroughError> {
        let mut dec = WireDecoder::new(bytes);
        let magic = dec.fixed::<8>()?;
        if &magic != UPGRADE_WIRE_MAGIC {
            return Err(invalid_upgrade("invalid upgrade state magic"));
        }
        let version = dec.u32()?;
        if version != UPGRADE_WIRE_VERSION {
            return Err(invalid_upgrade(format!(
                "unsupported upgrade state wire version {version}"
            )));
        }

        let gpu_count = dec.len(NV_MAX_DEVICES, 77, "assigned_gpus")?;
        let mut assigned_gpus = Vec::with_capacity(gpu_count);
        for _ in 0..gpu_count {
            assigned_gpus.push(decode_assigned_gpu(&mut dec)?);
        }

        let capabilities = CapabilityMask(dec.u32()?);

        let driver_abi = match dec.u8()? {
            0 => None,
            1 => {
                let major = dec.u32()?;
                let minor = dec.u32()?;
                let patch = dec.u32()?;
                let allow_unqualified = dec.bool()?;
                let abi = DriverAbi::for_version(
                    DriverVersion::new(major, minor, patch),
                    allow_unqualified,
                )
                .map_err(|e| invalid_upgrade(format!("upgrade driver ABI: {e}")))?;
                Some(abi)
            }
            tag => {
                return Err(invalid_upgrade(format!("invalid driver_abi tag {tag}")));
            }
        };

        let fd_count = dec.len(MAX_UPGRADE_FDS, 23, "open_fds")?;
        let mut open_fds = Vec::with_capacity(fd_count);
        for _ in 0..fd_count {
            open_fds.push(decode_passthrough_fd(&mut dec)?);
        }

        let object_tree = decode_object_tree(&mut dec)?;

        let uvm_initialized_with_sharing = dec.bool()?;

        let sharing_count = dec.len(MAX_UPGRADE_FDS, 4, "uvm_sharing_added")?;
        let mut uvm_sharing_added = Vec::with_capacity(sharing_count);
        for _ in 0..sharing_count {
            uvm_sharing_added.push(GuestFd(dec.u32()?));
        }

        let inst_count = dec.len(NV_MAX_DEVICES, 8, "device_instances")?;
        let mut device_instances = BTreeMap::new();
        for _ in 0..inst_count {
            let vidx = dec.u32()?;
            let inst = dec.u32()?;
            if device_instances.insert(vidx, inst).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate device_instances key {vidx}"
                )));
            }
        }

        let mmap_count = dec.len(MAX_UPGRADE_FDS, 12, "mmap_contexts")?;
        let mut mmap_contexts = BTreeMap::new();
        for _ in 0..mmap_count {
            let gfd = GuestFd(dec.u32()?);
            let len = dec.u64()?;
            if mmap_contexts.insert(gfd, len).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate mmap_contexts guest_fd {}",
                    gfd.0
                )));
            }
        }

        let client_fd_count = dec.len(MAX_UPGRADE_OBJECTS, 8, "client_fds")?;
        let mut client_fds = BTreeMap::new();
        for _ in 0..client_fd_count {
            let client = dec.u32()?;
            let bfd = BrokerFdId(dec.u32()?);
            if client_fds.insert(client, bfd).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate client_fds key 0x{client:x}"
                )));
            }
        }

        let pinned_extents = decode_pinned_snapshot(&mut dec)?;

        let os_pin_count = dec.len(MAX_UPGRADE_PINS, 24, "os_desc_pins")?;
        let mut os_desc_pins = Vec::with_capacity(os_pin_count);
        for _ in 0..os_pin_count {
            let pin_id = PinId(dec.u64()?);
            let extra_count = dec.len(MAX_UPGRADE_PINS, 8, "os_desc extra_pin_ids")?;
            let mut extra_pin_ids = Vec::with_capacity(extra_count);
            for _ in 0..extra_count {
                extra_pin_ids.push(PinId(dec.u64()?));
            }
            let mapping = TransientMapId(dec.u64()?);
            let owner_count = dec.len(MAX_UPGRADE_OWNERS, 8, "os_desc owners")?;
            let mut owners = Vec::with_capacity(owner_count);
            for _ in 0..owner_count {
                owners.push((dec.u32()?, dec.u32()?));
            }
            os_desc_pins.push(OsDescPinUpgradeEntry {
                pin_id,
                extra_pin_ids,
                mapping,
                owners,
            });
        }

        let dev_dir = dec.string("dev_dir")?;

        if dec.remaining() != 0 {
            return Err(invalid_upgrade(format!(
                "trailing {} byte(s) in upgrade state",
                dec.remaining()
            )));
        }

        Ok(Self {
            assigned_gpus,
            capabilities,
            driver_abi,
            open_fds,
            object_tree,
            uvm_initialized_with_sharing,
            uvm_sharing_added,
            dev_dir,
            device_instances,
            mmap_contexts,
            client_fds,
            pinned_extents,
            os_desc_pins,
        })
    }
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Current broker attachment role (`Active` or `Standby`).
    pub fn role(&self) -> BrokerRole {
        self.passthrough.role()
    }

    /// Promotes a `Standby` proxy to `Active` after the underlying broker's
    /// `CommitActive` has succeeded.
    pub fn commit_active(&self) {
        self.passthrough.commit_active();
    }

    /// Fences new ioctls on Warden A, waits up to `timeout` for in-flight
    /// device calls to drain, and exports a consistent [`NvidiaUpgradeState`].
    ///
    /// On success the lease fence stays armed so Warden A cannot mutate driver
    /// or proxy state before Standby calls `CommitActive`. If the handover is
    /// aborted before commit, call [`Self::resume_after_aborted_upgrade`] to
    /// clear the fence and resume service on Warden A.
    ///
    /// Refuses while the [`SnapshotGate`] is armed or fenced (cannot upgrade
    /// mid-CUDA-checkpoint).
    pub fn quiesce_and_export_upgrade_state(
        &self,
        timeout: Duration,
    ) -> Result<NvidiaUpgradeState, PassthroughError> {
        if self.passthrough.role() != BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation(
                "quiesce_and_export_upgrade_state",
            ));
        }
        match self.gate.state() {
            GateState::Open => {}
            GateState::Fenced => return Err(PassthroughError::Fenced),
            GateState::Armed => {
                return Err(invalid_upgrade(
                    "cannot export upgrade state while snapshot gate is Armed",
                ));
            }
        }
        let tracker = self.passthrough.in_flight_tracker();
        tracker.fence_and_drain(timeout)?;
        match self.export_upgrade_state_locked() {
            Ok(state) => Ok(state),
            Err(e) => {
                tracker.clear_upgrade_fence();
                Err(e)
            }
        }
    }

    /// Clears the upgrade quiesce fence set by
    /// [`Self::quiesce_and_export_upgrade_state`] when a standby handover is
    /// aborted before broker `CommitActive`. Does not clear a concurrent
    /// lease-deadline fence.
    pub fn resume_after_aborted_upgrade(&self) {
        self.passthrough.in_flight_tracker().clear_upgrade_fence();
    }

    /// Exports a consistent [`NvidiaUpgradeState`] from an already-quiesced
    /// proxy without altering the lease fence.
    ///
    /// Rejects if any ioctl is in flight, if any `RM_MAP_MEMORY` mmap context
    /// is mid-call, or if the [`SnapshotGate`] is not `Open`.
    pub fn export_upgrade_state(&self) -> Result<NvidiaUpgradeState, PassthroughError> {
        let remaining = self.passthrough.in_flight_tracker().in_flight_count();
        if remaining > 0 {
            return Err(PassthroughError::DrainTimedOut { remaining });
        }
        self.export_upgrade_state_locked()
    }

    fn export_upgrade_state_locked(&self) -> Result<NvidiaUpgradeState, PassthroughError> {
        match self.gate.state() {
            GateState::Open => {}
            GateState::Fenced => return Err(PassthroughError::Fenced),
            GateState::Armed => {
                return Err(invalid_upgrade(
                    "cannot export upgrade state while snapshot gate is Armed",
                ));
            }
        }
        // Acquire locks in a fixed order so concurrent callers cannot deadlock:
        // object_tree -> client_fds -> os_desc -> pinned -> mmap_contexts -> uvm_sharing_added -> device_instances.
        let object_tree = self
            .object_tree
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_state();
        let client_fds = self
            .client_fds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let os_desc_pins = {
            let d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            d.pins
                .iter()
                .map(|(&pin_id, pin)| OsDescPinUpgradeEntry {
                    pin_id,
                    extra_pin_ids: pin.extra_pin_ids.clone(),
                    mapping: pin.mapping,
                    owners: pin.owners.iter().copied().collect(),
                })
                .collect()
        };
        let mut pinned_extents = self
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_state();
        pinned_extents.card_fds = self
            .card_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mmap_contexts = {
            let map = self.mmap_contexts.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = BTreeMap::new();
            for (&gfd, &opt_len) in map.iter() {
                let len = opt_len.ok_or_else(|| {
                    invalid_upgrade(format!(
                        "cannot export upgrade state while mmap setup is in flight on guest_fd {}",
                        gfd.0
                    ))
                })?;
                out.insert(gfd, len);
            }
            out
        };
        let uvm_sharing_added = self
            .uvm_sharing_added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        let device_instances = self
            .device_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mapped_uvm_fds: BTreeSet<GuestFd> = self
            .uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|&(fd, _)| fd)
            .collect();
        let mut open_fds = self.passthrough.open_fds();
        let mut matched_uvm_fds = BTreeSet::new();
        for fd in &mut open_fds {
            if mapped_uvm_fds.contains(&fd.guest_fd) {
                if fd.device_kind != VirtualDeviceKind::NvidiaUvm {
                    return Err(invalid_upgrade(format!(
                        "uvm_mappings guest_fd {} has non-UVM kind {:?}",
                        fd.guest_fd.0, fd.device_kind
                    )));
                }
                fd.uvm_mappings_untracked = true;
                matched_uvm_fds.insert(fd.guest_fd);
            }
        }
        if matched_uvm_fds.len() != mapped_uvm_fds.len() {
            return Err(invalid_upgrade(
                "uvm_mappings references an unopened guest_fd",
            ));
        }
        let uvm_initialized_with_sharing =
            self.uvm_initialized_with_sharing.load(Ordering::Acquire);

        Ok(NvidiaUpgradeState {
            assigned_gpus: self.assigned_gpus.clone(),
            capabilities: self.capabilities,
            driver_abi: self.driver_abi,
            open_fds,
            object_tree,
            uvm_initialized_with_sharing,
            uvm_sharing_added,
            dev_dir: self.dev_dir.clone(),
            device_instances,
            mmap_contexts,
            client_fds,
            pinned_extents,
            os_desc_pins,
        })
    }

    /// Reconstructs an [`NvidiaProxy`] in a newly upgraded warden from
    /// [`NvidiaUpgradeState`], installing no-op [`GuestPin`] release handles
    /// for OS-descriptor pins (use [`Self::from_upgrade_state_with_pins`] when
    /// Warden B re-acquires live memory-manager pin guards).
    pub fn from_upgrade_state(
        broker: B,
        state: NvidiaUpgradeState,
        role: BrokerRole,
    ) -> Result<Self, PassthroughError> {
        Self::from_upgrade_state_with_pins(broker, state, role, |pe| {
            Ok(GuestPin::new(pe.extent, pe.address_space, || {}))
        })
    }

    /// Reconstructs an [`NvidiaProxy`] from [`NvidiaUpgradeState`], strictly
    /// validating every cross-table invariant and invoking `reattach_pin` for
    /// each live OS-descriptor pin so Warden B holds its own guest-memory pin.
    pub fn from_upgrade_state_with_pins<F>(
        broker: B,
        state: NvidiaUpgradeState,
        role: BrokerRole,
        mut reattach_pin: F,
    ) -> Result<Self, PassthroughError>
    where
        F: FnMut(&PinnedExtent) -> Result<GuestPin, PassthroughError>,
    {
        // 1. Validate assigned GPUs (contiguous virtual_index 0..N, unique virtual_gpu_id).
        if state.assigned_gpus.len() > NV_MAX_DEVICES {
            return Err(invalid_upgrade(format!(
                "assigned_gpus count {} exceeds NV_MAX_DEVICES ({NV_MAX_DEVICES})",
                state.assigned_gpus.len()
            )));
        }
        let mut seen_vgids = BTreeSet::new();
        for (idx, gpu) in state.assigned_gpus.iter().enumerate() {
            if gpu.virtual_index != idx as u32 {
                return Err(invalid_upgrade(format!(
                    "assigned_gpus[{idx}] has non-contiguous virtual_index {}",
                    gpu.virtual_index
                )));
            }
            if !seen_vgids.insert(gpu.virtual_gpu_id) {
                return Err(invalid_upgrade(format!(
                    "duplicate virtual_gpu_id 0x{:x} in upgrade state",
                    gpu.virtual_gpu_id
                )));
            }
        }

        // 2. Validate and restore open passthrough FDs.
        let passthrough = PassthroughDevice::with_config(broker, role, MAX_IOCTL_PARAM_BYTES);
        let mut fd_by_guest: BTreeMap<GuestFd, VirtualDeviceKind> = BTreeMap::new();
        let mut open_broker_fds: BTreeSet<BrokerFdId> = BTreeSet::new();
        for fd in &state.open_fds {
            if (fd.capabilities.0 & !state.capabilities.0) != 0 {
                return Err(invalid_upgrade(format!(
                    "open_fd guest_fd {} capabilities {:#x} exceed proxy capabilities {:#x}",
                    fd.guest_fd.0, fd.capabilities.0, state.capabilities.0
                )));
            }
            if let VirtualDeviceKind::NvidiaGpu { virtual_minor } = fd.device_kind {
                if (virtual_minor as usize) >= state.assigned_gpus.len() {
                    return Err(invalid_upgrade(format!(
                        "open_fd guest_fd {} virtual_minor {virtual_minor} out of range (assigned_gpus={})",
                        fd.guest_fd.0,
                        state.assigned_gpus.len()
                    )));
                }
                if fd.virtual_minor != virtual_minor {
                    return Err(invalid_upgrade(format!(
                        "open_fd guest_fd {} virtual_minor {} disagrees with device_kind virtual_minor {virtual_minor}",
                        fd.guest_fd.0, fd.virtual_minor
                    )));
                }
            }
            if fd.uvm_mappings_untracked && fd.device_kind != VirtualDeviceKind::NvidiaUvm {
                return Err(invalid_upgrade(format!(
                    "open_fd guest_fd {} has uvm_mappings_untracked on non-UVM kind {:?}",
                    fd.guest_fd.0, fd.device_kind
                )));
            }
            fd_by_guest.insert(fd.guest_fd, fd.device_kind);
            open_broker_fds.insert(fd.broker_fd);
        }
        let card_fds = &state.pinned_extents.card_fds;
        if !card_fds.is_empty() && card_fds.len() != state.assigned_gpus.len() {
            return Err(invalid_upgrade("card pin count differs from assignment"));
        }
        let mut seen = BTreeSet::new();
        if card_fds
            .iter()
            .any(|fd| open_broker_fds.contains(fd) || !seen.insert(fd))
        {
            return Err(invalid_upgrade("card pin repeats a broker descriptor"));
        }
        passthrough.restore_fds(state.open_fds)?;

        // 3. Validate and restore RM object tree.
        for entry in &state.object_tree.entries {
            if entry.kind == RmObjectKind::RootClient {
                if entry.object != RmObjectHandle(entry.client.0) {
                    return Err(invalid_upgrade(format!(
                        "RootClient 0x{:x} has mismatched object handle 0x{:x}",
                        entry.client.0, entry.object.0
                    )));
                }
                if entry.parent.is_some() {
                    return Err(invalid_upgrade(format!(
                        "RootClient 0x{:x} must not have a parent",
                        entry.client.0
                    )));
                }
            } else {
                if entry.parent.is_none() {
                    return Err(invalid_upgrade(format!(
                        "non-RootClient object (0x{:x}, 0x{:x}) must have a parent",
                        entry.client.0, entry.object.0
                    )));
                }
                if let RmObjectKind::Device { virtual_gpu_index }
                | RmObjectKind::SubDevice { virtual_gpu_index } = entry.kind
                    && (virtual_gpu_index as usize) >= state.assigned_gpus.len()
                {
                    return Err(invalid_upgrade(format!(
                        "RM object (0x{:x}, 0x{:x}) virtual_gpu_index {virtual_gpu_index} out of range (assigned_gpus={})",
                        entry.client.0,
                        entry.object.0,
                        state.assigned_gpus.len()
                    )));
                }
            }
        }
        let object_tree = RmObjectTree::from_snapshot(&state.object_tree)
            .map_err(|e| invalid_upgrade(format!("invalid RM object tree snapshot: {e}")))?;
        if object_tree.total_device_vram_bytes() != state.object_tree.total_device_vram_bytes
            || object_tree.total_uvm_bytes() != state.object_tree.total_uvm_bytes
        {
            return Err(invalid_upgrade(
                "RM object tree snapshot byte totals disagree with entries",
            ));
        }

        // 4. Validate and restore pinned-extent tracker.
        let pinned = PinnedExtentTracker::from_snapshot(&state.pinned_extents)
            .map_err(|e| invalid_upgrade(format!("invalid pinned extent snapshot: {e}")))?;

        // 5. Validate uvm_sharing_added (unique open NvidiaUvm guest FDs).
        let mut uvm_sharing_added = BTreeSet::new();
        for gfd in state.uvm_sharing_added {
            match fd_by_guest.get(&gfd) {
                Some(VirtualDeviceKind::NvidiaUvm) => {}
                Some(other) => {
                    return Err(invalid_upgrade(format!(
                        "uvm_sharing_added guest_fd {} has non-UVM kind {other:?}",
                        gfd.0
                    )));
                }
                None => {
                    return Err(invalid_upgrade(format!(
                        "uvm_sharing_added references unknown guest_fd {}",
                        gfd.0
                    )));
                }
            }
            if !uvm_sharing_added.insert(gfd) {
                return Err(invalid_upgrade(format!(
                    "duplicate uvm_sharing_added guest_fd {}",
                    gfd.0
                )));
            }
        }

        // 6. Validate mmap_contexts (open guest FDs).
        let mut mmap_contexts = BTreeMap::new();
        for (gfd, len) in state.mmap_contexts {
            if !fd_by_guest.contains_key(&gfd) {
                return Err(invalid_upgrade(format!(
                    "mmap_contexts references unknown guest_fd {}",
                    gfd.0
                )));
            }
            mmap_contexts.insert(gfd, Some(len));
        }

        // 7. Validate device_instances keys against assigned_gpus.
        let gpu_len = state.assigned_gpus.len() as u32;
        for &vidx in state.device_instances.keys() {
            if vidx >= gpu_len {
                return Err(invalid_upgrade(format!(
                    "device_instances virtual index {vidx} out of range 0..{gpu_len}"
                )));
            }
        }

        // 8. Validate client_fds (each client is a live RootClient, each broker_fd is open).
        for (&client, &bfd) in &state.client_fds {
            if !open_broker_fds.contains(&bfd) {
                return Err(invalid_upgrade(format!(
                    "client_fds client 0x{client:x} references unopened broker_fd {}",
                    bfd.0
                )));
            }
            match object_tree.get(RmClientHandle(client), RmObjectHandle(client)) {
                Some(node) if node.kind == RmObjectKind::RootClient => {}
                _ => {
                    return Err(invalid_upgrade(format!(
                        "client_fds references unknown root client 0x{client:x}"
                    )));
                }
            }
        }

        // 9. Validate os_desc_pins against pinned_extents and object_tree, and reattach pins.
        let mut os_desc = OsDescriptors::default();
        let mut seen_mappings = BTreeSet::new();
        let mut os_desc_pin_ids = BTreeSet::new();
        for entry in state.os_desc_pins {
            if entry.owners.is_empty() {
                return Err(invalid_upgrade(format!(
                    "os_desc pin {} has no owners",
                    entry.pin_id.0
                )));
            }
            if !os_desc_pin_ids.insert(entry.pin_id) {
                return Err(invalid_upgrade(format!(
                    "duplicate os_desc pin_id {}",
                    entry.pin_id.0
                )));
            }
            for &extra_id in &entry.extra_pin_ids {
                if !os_desc_pin_ids.insert(extra_id) {
                    return Err(invalid_upgrade(format!(
                        "duplicate os_desc pin_id {}",
                        extra_id.0
                    )));
                }
            }
            if !seen_mappings.insert(entry.mapping) {
                return Err(invalid_upgrade(format!(
                    "duplicate os_desc transient mapping {}",
                    entry.mapping.0
                )));
            }
            let mut pins = Vec::with_capacity(1 + entry.extra_pin_ids.len());
            for pid in std::iter::once(entry.pin_id).chain(entry.extra_pin_ids.iter().copied()) {
                let pe = pinned.get(pid).ok_or_else(|| {
                    invalid_upgrade(format!("os_desc pin {} missing from pinned_extents", pid.0))
                })?;
                let pin = reattach_pin(&pe)?;
                if pin.extent != pe.extent || pin.space != pe.address_space {
                    return Err(invalid_upgrade(format!(
                        "reattach_pin for pin {} returned mismatched extent or address space",
                        pid.0
                    )));
                }
                pins.push(pin);
            }
            let mut owner_set = BTreeSet::new();
            for &(client, obj) in &entry.owners {
                match object_tree.get(RmClientHandle(client), RmObjectHandle(obj)) {
                    Some(node)
                        if node.kind
                            == RmObjectKind::HostPinnedMemory {
                                pin_id: entry.pin_id,
                            } => {}
                    _ => {
                        return Err(invalid_upgrade(format!(
                            "os_desc pin {} owner (0x{client:x}, 0x{obj:x}) missing or kind mismatch in object_tree",
                            entry.pin_id.0
                        )));
                    }
                }
                if !owner_set.insert((client, obj)) {
                    return Err(invalid_upgrade(format!(
                        "duplicate owner (0x{client:x}, 0x{obj:x}) on os_desc pin {}",
                        entry.pin_id.0
                    )));
                }
                if os_desc.owners.insert((client, obj), entry.pin_id).is_some() {
                    return Err(invalid_upgrade(format!(
                        "owner (0x{client:x}, 0x{obj:x}) claimed by multiple os_desc pins"
                    )));
                }
            }
            os_desc.pins.insert(
                entry.pin_id,
                OsDescPin {
                    mapping: entry.mapping,
                    extra_pin_ids: entry.extra_pin_ids,
                    pins,
                    owners: owner_set,
                },
            );
        }

        // Every `HostPinnedMemory { pin_id }` in `object_tree` whose `pin_id` is
        // tracked by `os_desc_pins` must appear in `os_desc.owners`, otherwise
        // freeing another duplicate could prematurely unmap the broker's mirror.
        for entry in &state.object_tree.entries {
            if let RmObjectKind::HostPinnedMemory { pin_id } = entry.kind
                && os_desc_pin_ids.contains(&pin_id)
                && os_desc.owners.get(&(entry.client.0, entry.object.0)) != Some(&pin_id)
            {
                return Err(invalid_upgrade(format!(
                    "object_tree HostPinnedMemory (0x{:x}, 0x{:x}) for os_desc pin {} missing from os_desc_pins owners",
                    entry.client.0, entry.object.0, pin_id.0
                )));
            }
        }

        // Every pinned extent not governed by an OsDescPin (where duplicates can
        // outlive the original allocating FD) must belong to an open broker FD.
        for pe in pinned.iter() {
            if !os_desc_pin_ids.contains(&pe.id) && !open_broker_fds.contains(&pe.owner_fd) {
                return Err(invalid_upgrade(format!(
                    "pinned extent {} references unopened owner_fd {}",
                    pe.id.0, pe.owner_fd.0
                )));
            }
        }

        if state.dev_dir.is_empty() {
            return Err(invalid_upgrade("dev_dir must not be empty"));
        }

        Ok(Self {
            passthrough,
            card_pins: Mutex::new(state.pinned_extents.card_fds),
            assigned_gpus: state.assigned_gpus,
            capabilities: state.capabilities,
            driver_abi: state.driver_abi,
            filter: build_nvidia_ioctl_filter(),
            object_tree: RwLock::new(object_tree),
            gate: SnapshotGate::new(),
            uvm_initialized_with_sharing: std::sync::atomic::AtomicBool::new(
                state.uvm_initialized_with_sharing,
            ),
            uvm_sharing_added: Mutex::new(uvm_sharing_added),
            dev_dir: state.dev_dir,
            device_instances: Mutex::new(state.device_instances),
            denied: Mutex::new(BTreeMap::new()),
            mmap_contexts: Mutex::new(mmap_contexts),
            os_desc: Mutex::new(os_desc),
            pinned: Mutex::new(pinned),
            client_fds: Mutex::new(state.client_fds),
            uvm_mappings: Mutex::new(BTreeMap::new()),
            next_uvm_mapping_id: std::sync::atomic::AtomicU64::new(1),
        })
    }
}

fn invalid_upgrade(msg: impl Into<String>) -> PassthroughError {
    PassthroughError::InvalidArgument(msg.into())
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency wire encoder/decoder for NvidiaUpgradeState
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WireEncoder {
    buf: Vec<u8>,
}

impl WireEncoder {
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    fn len(&mut self, n: usize, cap: usize, label: &str) -> Result<(), PassthroughError> {
        if n > cap {
            return Err(invalid_upgrade(format!(
                "upgrade state {label} length {n} exceeds cap {cap}"
            )));
        }
        let n32 = u32::try_from(n)
            .map_err(|_| invalid_upgrade(format!("upgrade state {label} length overflows u32")))?;
        self.u32(n32);
        Ok(())
    }

    fn str(&mut self, s: &str, label: &str) -> Result<(), PassthroughError> {
        self.len(s.len(), MAX_UPGRADE_STR_BYTES, label)?;
        self.bytes(s.as_bytes());
        Ok(())
    }
}

struct WireDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireDecoder<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], PassthroughError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| invalid_upgrade("upgrade state offset overflow"))?;
        if end > self.buf.len() {
            return Err(invalid_upgrade("unexpected EOF decoding upgrade state"));
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], PassthroughError> {
        let slice = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, PassthroughError> {
        Ok(self.fixed::<1>()?[0])
    }

    fn bool(&mut self) -> Result<bool, PassthroughError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(invalid_upgrade(format!("invalid bool byte {b}"))),
        }
    }

    fn u16(&mut self) -> Result<u16, PassthroughError> {
        Ok(u16::from_le_bytes(self.fixed::<2>()?))
    }

    fn u32(&mut self) -> Result<u32, PassthroughError> {
        Ok(u32::from_le_bytes(self.fixed::<4>()?))
    }

    fn u64(&mut self) -> Result<u64, PassthroughError> {
        Ok(u64::from_le_bytes(self.fixed::<8>()?))
    }

    fn len(
        &mut self,
        cap: usize,
        min_item_bytes: usize,
        label: &str,
    ) -> Result<usize, PassthroughError> {
        let n = self.u32()? as usize;
        if n > cap {
            return Err(invalid_upgrade(format!(
                "upgrade state {label} length {n} exceeds cap {cap}"
            )));
        }
        if n.checked_mul(min_item_bytes)
            .is_none_or(|need| need > self.remaining())
        {
            return Err(invalid_upgrade(format!(
                "upgrade state {label} length {n} requires more than remaining {} byte(s)",
                self.remaining()
            )));
        }
        Ok(n)
    }

    fn string(&mut self, label: &str) -> Result<String, PassthroughError> {
        let n = self.len(MAX_UPGRADE_STR_BYTES, 1, label)?;
        let raw = self.take(n)?;
        let s = std::str::from_utf8(raw)
            .map_err(|_| invalid_upgrade(format!("non-UTF-8 string in {label}")))?;
        Ok(s.to_owned())
    }
}

fn encode_assigned_gpu(enc: &mut WireEncoder, gpu: &AssignedGpu) -> Result<(), PassthroughError> {
    enc.u32(gpu.virtual_index);
    enc.u32(gpu.virtual_gpu_id);
    enc.u32(gpu.host_minor);
    enc.u32(gpu.host_gpu_id);
    enc.u32(gpu.pci_domain);
    enc.u8(gpu.pci_bus);
    enc.u8(gpu.pci_slot);
    enc.u8(gpu.pci_function);
    enc.u16(gpu.pci_vendor_id);
    enc.u16(gpu.pci_device_id);
    enc.str(&gpu.model_name, "model_name")?;
    enc.str(&gpu.driver_version, "driver_version")?;
    enc.bytes(&gpu.host_uuid.0);
    enc.u64(gpu.total_vram_bytes);
    match &gpu.mig_slice {
        None => enc.u8(0),
        Some(m) => {
            enc.u8(1);
            enc.u32(m.gi_id);
            enc.u32(m.ci_id);
            enc.u32(m.gi_cap_minor);
            enc.u32(m.ci_cap_minor);
            enc.str(&m.slice_profile, "slice_profile")?;
            enc.bytes(&m.mig_uuid.0);
            enc.u64(m.memory_bytes);
        }
    }
    enc.bytes(&gpu.guest_uuid.0);
    match gpu.guest_pci {
        None => enc.u8(0),
        Some(p) => {
            enc.u8(1);
            enc.u32(p.domain);
            enc.u8(p.bus);
            enc.u8(p.slot);
            enc.u8(p.function);
        }
    }
    Ok(())
}

fn decode_assigned_gpu(dec: &mut WireDecoder<'_>) -> Result<AssignedGpu, PassthroughError> {
    let virtual_index = dec.u32()?;
    let virtual_gpu_id = dec.u32()?;
    let host_minor = dec.u32()?;
    let host_gpu_id = dec.u32()?;
    let pci_domain = dec.u32()?;
    let pci_bus = dec.u8()?;
    let pci_slot = dec.u8()?;
    let pci_function = dec.u8()?;
    let pci_vendor_id = dec.u16()?;
    let pci_device_id = dec.u16()?;
    let model_name = dec.string("model_name")?;
    let driver_version = dec.string("driver_version")?;
    let host_uuid = GpuUuid(dec.fixed::<16>()?);
    let total_vram_bytes = dec.u64()?;
    let mig_slice = match dec.u8()? {
        0 => None,
        1 => Some(MigSliceAssignment {
            gi_id: dec.u32()?,
            ci_id: dec.u32()?,
            gi_cap_minor: dec.u32()?,
            ci_cap_minor: dec.u32()?,
            slice_profile: dec.string("slice_profile")?,
            mig_uuid: GpuUuid(dec.fixed::<16>()?),
            memory_bytes: dec.u64()?,
        }),
        tag => return Err(invalid_upgrade(format!("invalid mig_slice tag {tag}"))),
    };
    let guest_uuid = GpuUuid(dec.fixed::<16>()?);
    let guest_pci = match dec.u8()? {
        0 => None,
        1 => Some(PciLocation {
            domain: dec.u32()?,
            bus: dec.u8()?,
            slot: dec.u8()?,
            function: dec.u8()?,
        }),
        tag => return Err(invalid_upgrade(format!("invalid guest_pci tag {tag}"))),
    };
    Ok(AssignedGpu {
        virtual_index,
        virtual_gpu_id,
        host_minor,
        host_gpu_id,
        pci_domain,
        pci_bus,
        pci_slot,
        pci_function,
        pci_vendor_id,
        pci_device_id,
        model_name,
        driver_version,
        host_uuid,
        total_vram_bytes,
        mig_slice,
        guest_uuid,
        guest_pci,
    })
}

fn encode_passthrough_fd(enc: &mut WireEncoder, fd: &PassthroughFd) {
    enc.u32(fd.guest_fd.0);
    enc.u32(fd.broker_fd.0);
    match fd.device_kind {
        VirtualDeviceKind::NvidiaCtl => enc.u8(0),
        VirtualDeviceKind::NvidiaGpu { virtual_minor } => {
            enc.u8(1);
            enc.u32(virtual_minor);
        }
        VirtualDeviceKind::NvidiaUvm => enc.u8(2),
        VirtualDeviceKind::NvidiaCaps { cap_minor } => {
            enc.u8(3);
            enc.u32(cap_minor);
        }
        VirtualDeviceKind::Custom {
            kind_id,
            virtual_minor,
        } => {
            enc.u8(4);
            enc.u32(kind_id);
            enc.u32(virtual_minor);
        }
    }
    enc.u32(fd.virtual_minor);
    enc.u32(fd.capabilities.0);
    enc.u32(fd.open_flags);
    enc.bool(fd.non_savable);
    enc.bool(fd.uvm_mappings_untracked);
}

fn decode_passthrough_fd(dec: &mut WireDecoder<'_>) -> Result<PassthroughFd, PassthroughError> {
    let guest_fd = GuestFd(dec.u32()?);
    let broker_fd = BrokerFdId(dec.u32()?);
    let device_kind = match dec.u8()? {
        0 => VirtualDeviceKind::NvidiaCtl,
        1 => VirtualDeviceKind::NvidiaGpu {
            virtual_minor: dec.u32()?,
        },
        2 => VirtualDeviceKind::NvidiaUvm,
        3 => VirtualDeviceKind::NvidiaCaps {
            cap_minor: dec.u32()?,
        },
        4 => VirtualDeviceKind::Custom {
            kind_id: dec.u32()?,
            virtual_minor: dec.u32()?,
        },
        tag => return Err(invalid_upgrade(format!("invalid device_kind tag {tag}"))),
    };
    let virtual_minor = dec.u32()?;
    let capabilities = CapabilityMask(dec.u32()?);
    let open_flags = dec.u32()?;
    let non_savable = dec.bool()?;
    let uvm_mappings_untracked = dec.bool()?;
    Ok(PassthroughFd {
        guest_fd,
        broker_fd,
        device_kind,
        virtual_minor,
        capabilities,
        open_flags,
        non_savable,
        uvm_mappings_untracked,
    })
}

fn encode_object_tree(
    enc: &mut WireEncoder,
    snap: &RmObjectTreeSnapshot,
) -> Result<(), PassthroughError> {
    enc.u64(snap.total_device_vram_bytes);
    enc.u64(snap.total_uvm_bytes);
    enc.len(snap.entries.len(), MAX_UPGRADE_OBJECTS, "object_tree")?;
    for e in &snap.entries {
        enc.u32(e.client.0);
        enc.u32(e.object.0);
        match e.parent {
            None => enc.u8(0),
            Some(p) => {
                enc.u8(1);
                enc.u32(p.0);
            }
        }
        encode_rm_kind(enc, e.kind);
        enc.len(e.extra_deps.len(), MAX_UPGRADE_DEPS, "extra_deps")?;
        for &(dc, dobj) in &e.extra_deps {
            enc.u32(dc.0);
            enc.u32(dobj.0);
        }
    }
    Ok(())
}

fn decode_object_tree(dec: &mut WireDecoder<'_>) -> Result<RmObjectTreeSnapshot, PassthroughError> {
    let total_device_vram_bytes = dec.u64()?;
    let total_uvm_bytes = dec.u64()?;
    let count = dec.len(MAX_UPGRADE_OBJECTS, 14, "object_tree")?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let client = RmClientHandle(dec.u32()?);
        let object = RmObjectHandle(dec.u32()?);
        let parent = match dec.u8()? {
            0 => None,
            1 => Some(RmObjectHandle(dec.u32()?)),
            tag => return Err(invalid_upgrade(format!("invalid parent tag {tag}"))),
        };
        let kind = decode_rm_kind(dec)?;
        let dep_count = dec.len(MAX_UPGRADE_DEPS, 8, "extra_deps")?;
        let mut extra_deps = Vec::with_capacity(dep_count);
        for _ in 0..dep_count {
            extra_deps.push((RmClientHandle(dec.u32()?), RmObjectHandle(dec.u32()?)));
        }
        entries.push(RmObjectSnapshotEntry {
            client,
            object,
            parent,
            kind,
            extra_deps,
        });
    }
    Ok(RmObjectTreeSnapshot {
        entries,
        total_device_vram_bytes,
        total_uvm_bytes,
    })
}

fn encode_rm_kind(enc: &mut WireEncoder, kind: RmObjectKind) {
    match kind {
        RmObjectKind::RootClient => enc.u8(0),
        RmObjectKind::Device { virtual_gpu_index } => {
            enc.u8(1);
            enc.u32(virtual_gpu_index);
        }
        RmObjectKind::SubDevice { virtual_gpu_index } => {
            enc.u8(2);
            enc.u32(virtual_gpu_index);
        }
        RmObjectKind::ComputeContext => enc.u8(3),
        RmObjectKind::DeviceMemory { bytes } => {
            enc.u8(4);
            enc.u64(bytes);
        }
        RmObjectKind::HostPinnedMemory { pin_id } => {
            enc.u8(5);
            enc.u64(pin_id.0);
        }
        RmObjectKind::UvmAllocation { bytes } => {
            enc.u8(6);
            enc.u64(bytes);
        }
        RmObjectKind::GraphicsContext => enc.u8(7),
        RmObjectKind::VideoContext => enc.u8(8),
        RmObjectKind::MigPartitionRef { gi_id, ci_id } => {
            enc.u8(9);
            enc.u32(gi_id);
            enc.u32(ci_id);
        }
        RmObjectKind::ImexSession => enc.u8(10),
        RmObjectKind::ShareableExportHandle => enc.u8(11),
        RmObjectKind::MulticastObject => enc.u8(12),
        RmObjectKind::EventOsDescriptor { broker_fd } => {
            enc.u8(13);
            enc.u32(broker_fd.0);
        }
        RmObjectKind::MiscNonRestorable { class_id } => {
            enc.u8(14);
            enc.u32(class_id);
        }
    }
}

fn decode_rm_kind(dec: &mut WireDecoder<'_>) -> Result<RmObjectKind, PassthroughError> {
    match dec.u8()? {
        0 => Ok(RmObjectKind::RootClient),
        1 => Ok(RmObjectKind::Device {
            virtual_gpu_index: dec.u32()?,
        }),
        2 => Ok(RmObjectKind::SubDevice {
            virtual_gpu_index: dec.u32()?,
        }),
        3 => Ok(RmObjectKind::ComputeContext),
        4 => Ok(RmObjectKind::DeviceMemory { bytes: dec.u64()? }),
        5 => Ok(RmObjectKind::HostPinnedMemory {
            pin_id: PinId(dec.u64()?),
        }),
        6 => Ok(RmObjectKind::UvmAllocation { bytes: dec.u64()? }),
        7 => Ok(RmObjectKind::GraphicsContext),
        8 => Ok(RmObjectKind::VideoContext),
        9 => Ok(RmObjectKind::MigPartitionRef {
            gi_id: dec.u32()?,
            ci_id: dec.u32()?,
        }),
        10 => Ok(RmObjectKind::ImexSession),
        11 => Ok(RmObjectKind::ShareableExportHandle),
        12 => Ok(RmObjectKind::MulticastObject),
        13 => Ok(RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(dec.u32()?),
        }),
        14 => Ok(RmObjectKind::MiscNonRestorable {
            class_id: dec.u32()?,
        }),
        tag => Err(invalid_upgrade(format!("invalid RmObjectKind tag {tag}"))),
    }
}

fn encode_pinned_snapshot(
    enc: &mut WireEncoder,
    snap: &PinnedExtentSnapshot,
) -> Result<(), PassthroughError> {
    enc.len(snap.card_fds.len(), NV_MAX_DEVICES, "card pins")?;
    for fd in &snap.card_fds {
        enc.u32(fd.0);
    }
    enc.u64(snap.next_pin_id);
    enc.len(snap.pins.len(), MAX_UPGRADE_PINS, "pinned_extents")?;
    for p in &snap.pins {
        enc.u64(p.id.0);
        enc.u32(p.owner_fd.0);
        enc.u64(p.address_space.0);
        enc.u64(p.guest_range.start);
        enc.u64(p.guest_range.len);
        enc.u64(p.extent.region.0);
        enc.u64(p.extent.offset);
        enc.u64(p.extent.len);
        match p.rm_owner {
            None => enc.u8(0),
            Some((c, o)) => {
                enc.u8(1);
                enc.u32(c);
                enc.u32(o);
            }
        }
    }
    Ok(())
}

fn decode_pinned_snapshot(
    dec: &mut WireDecoder<'_>,
) -> Result<PinnedExtentSnapshot, PassthroughError> {
    let count = dec.len(NV_MAX_DEVICES, 4, "card pins")?;
    let mut card_fds = Vec::with_capacity(count);
    for _ in 0..count {
        card_fds.push(BrokerFdId(dec.u32()?));
    }
    let next_pin_id = dec.u64()?;
    let count = dec.len(MAX_UPGRADE_PINS, 61, "pinned_extents")?;
    let mut pins = Vec::with_capacity(count);
    for _ in 0..count {
        let id = PinId(dec.u64()?);
        let owner_fd = BrokerFdId(dec.u32()?);
        let address_space = AddressSpaceId(dec.u64()?);
        let guest_start = dec.u64()?;
        let guest_len = dec.u64()?;
        let region = RegionId(dec.u64()?);
        let offset = dec.u64()?;
        let ext_len = dec.u64()?;
        let rm_owner = match dec.u8()? {
            0 => None,
            1 => Some((dec.u32()?, dec.u32()?)),
            tag => return Err(invalid_upgrade(format!("invalid rm_owner tag {tag}"))),
        };
        pins.push(PinnedExtent {
            id,
            owner_fd,
            address_space,
            guest_range: GuestRange::new(guest_start, guest_len),
            extent: ExtentRun {
                region,
                offset,
                len: ext_len,
            },
            rm_owner,
        });
    }
    Ok(PinnedExtentSnapshot {
        card_fds,
        next_pin_id,
        pins,
    })
}
