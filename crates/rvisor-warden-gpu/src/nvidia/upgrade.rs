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

use rvisor_common::bin::{BinError, BinReader, BinWriter};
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
const UPGRADE_WIRE_VERSION: u32 = 2;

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
        let mut enc = BinWriter::new();
        enc.put_bytes(UPGRADE_WIRE_MAGIC);
        enc.put_u32(UPGRADE_WIRE_VERSION);

        if self.assigned_gpus.len() > NV_MAX_DEVICES {
            return Err(invalid_upgrade(format!(
                "assigned_gpus count {} exceeds NV_MAX_DEVICES ({NV_MAX_DEVICES})",
                self.assigned_gpus.len()
            )));
        }
        put_bounded_len(
            &mut enc,
            self.assigned_gpus.len(),
            NV_MAX_DEVICES,
            "assigned_gpus",
        )?;
        for gpu in &self.assigned_gpus {
            encode_assigned_gpu(&mut enc, gpu)?;
        }

        enc.put_u32(self.capabilities.0);

        match self.driver_abi {
            None => enc.put_u8(0),
            Some(abi) => {
                enc.put_u8(1);
                let v = abi.version();
                enc.put_u32(v.major);
                enc.put_u32(v.minor);
                enc.put_u32(v.patch);
                enc.put_bool(abi.status() == DriverSupportStatus::Unqualified);
            }
        }

        put_bounded_len(&mut enc, self.open_fds.len(), MAX_UPGRADE_FDS, "open_fds")?;
        for fd in &self.open_fds {
            encode_passthrough_fd(&mut enc, fd);
        }

        encode_object_tree(&mut enc, &self.object_tree)?;

        enc.put_bool(self.uvm_initialized_with_sharing);

        put_bounded_len(
            &mut enc,
            self.uvm_sharing_added.len(),
            MAX_UPGRADE_FDS,
            "uvm_sharing_added",
        )?;
        for &gfd in &self.uvm_sharing_added {
            enc.put_u32(gfd.0);
        }

        put_bounded_len(
            &mut enc,
            self.device_instances.len(),
            NV_MAX_DEVICES,
            "device_instances",
        )?;
        for (&vidx, &inst) in &self.device_instances {
            enc.put_u32(vidx);
            enc.put_u32(inst);
        }

        put_bounded_len(
            &mut enc,
            self.mmap_contexts.len(),
            MAX_UPGRADE_FDS,
            "mmap_contexts",
        )?;
        for (&gfd, &len) in &self.mmap_contexts {
            enc.put_u32(gfd.0);
            enc.put_u64(len);
        }

        put_bounded_len(
            &mut enc,
            self.client_fds.len(),
            MAX_UPGRADE_OBJECTS,
            "client_fds",
        )?;
        for (&client, &bfd) in &self.client_fds {
            enc.put_u32(client);
            enc.put_u32(bfd.0);
        }

        encode_pinned_snapshot(&mut enc, &self.pinned_extents)?;

        put_bounded_len(
            &mut enc,
            self.os_desc_pins.len(),
            MAX_UPGRADE_PINS,
            "os_desc_pins",
        )?;
        for entry in &self.os_desc_pins {
            enc.put_u64(entry.pin_id.0);
            put_bounded_len(
                &mut enc,
                entry.extra_pin_ids.len(),
                MAX_UPGRADE_PINS,
                "os_desc extra_pin_ids",
            )?;
            for &extra in &entry.extra_pin_ids {
                enc.put_u64(extra.0);
            }
            enc.put_u64(entry.mapping.0);
            put_bounded_len(
                &mut enc,
                entry.owners.len(),
                MAX_UPGRADE_OWNERS,
                "os_desc owners",
            )?;
            for &(client, obj) in &entry.owners {
                enc.put_u32(client);
                enc.put_u32(obj);
            }
        }

        put_bounded_str(&mut enc, &self.dev_dir, "dev_dir")?;

        Ok(enc.into_vec())
    }

    /// Decodes a binary upgrade state produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, PassthroughError> {
        let mut dec = BinReader::new(bytes);
        let magic = dec.get_exact::<8>().map_err(bin_err)?;
        if &magic != UPGRADE_WIRE_MAGIC {
            return Err(invalid_upgrade("invalid upgrade state magic"));
        }
        let version = dec.get_u32().map_err(bin_err)?;
        if version != UPGRADE_WIRE_VERSION {
            return Err(invalid_upgrade(format!(
                "unsupported upgrade state wire version {version}"
            )));
        }

        let gpu_count = get_bounded_len(&mut dec, NV_MAX_DEVICES, 77, "assigned_gpus")?;
        let mut assigned_gpus = Vec::with_capacity(gpu_count);
        for _ in 0..gpu_count {
            assigned_gpus.push(decode_assigned_gpu(&mut dec)?);
        }

        let capabilities = CapabilityMask(dec.get_u32().map_err(bin_err)?);

        let driver_abi = match dec.get_u8().map_err(bin_err)? {
            0 => None,
            1 => {
                let major = dec.get_u32().map_err(bin_err)?;
                let minor = dec.get_u32().map_err(bin_err)?;
                let patch = dec.get_u32().map_err(bin_err)?;
                let allow_unqualified = dec.get_bool().map_err(bin_err)?;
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

        let fd_count = get_bounded_len(&mut dec, MAX_UPGRADE_FDS, 23, "open_fds")?;
        let mut open_fds = Vec::with_capacity(fd_count);
        for _ in 0..fd_count {
            open_fds.push(decode_passthrough_fd(&mut dec)?);
        }

        let object_tree = decode_object_tree(&mut dec)?;

        let uvm_initialized_with_sharing = dec.get_bool().map_err(bin_err)?;

        let sharing_count = get_bounded_len(&mut dec, MAX_UPGRADE_FDS, 4, "uvm_sharing_added")?;
        let mut uvm_sharing_added = Vec::with_capacity(sharing_count);
        for _ in 0..sharing_count {
            uvm_sharing_added.push(GuestFd(dec.get_u32().map_err(bin_err)?));
        }

        let inst_count = get_bounded_len(&mut dec, NV_MAX_DEVICES, 8, "device_instances")?;
        let mut device_instances = BTreeMap::new();
        for _ in 0..inst_count {
            let vidx = dec.get_u32().map_err(bin_err)?;
            let inst = dec.get_u32().map_err(bin_err)?;
            if device_instances.insert(vidx, inst).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate device_instances key {vidx}"
                )));
            }
        }

        let mmap_count = get_bounded_len(&mut dec, MAX_UPGRADE_FDS, 12, "mmap_contexts")?;
        let mut mmap_contexts = BTreeMap::new();
        for _ in 0..mmap_count {
            let gfd = GuestFd(dec.get_u32().map_err(bin_err)?);
            let len = dec.get_u64().map_err(bin_err)?;
            if mmap_contexts.insert(gfd, len).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate mmap_contexts guest_fd {}",
                    gfd.0
                )));
            }
        }

        let client_fd_count = get_bounded_len(&mut dec, MAX_UPGRADE_OBJECTS, 8, "client_fds")?;
        let mut client_fds = BTreeMap::new();
        for _ in 0..client_fd_count {
            let client = dec.get_u32().map_err(bin_err)?;
            let bfd = BrokerFdId(dec.get_u32().map_err(bin_err)?);
            if client_fds.insert(client, bfd).is_some() {
                return Err(invalid_upgrade(format!(
                    "duplicate client_fds key 0x{client:x}"
                )));
            }
        }

        let pinned_extents = decode_pinned_snapshot(&mut dec)?;

        let os_pin_count = get_bounded_len(&mut dec, MAX_UPGRADE_PINS, 24, "os_desc_pins")?;
        let mut os_desc_pins = Vec::with_capacity(os_pin_count);
        for _ in 0..os_pin_count {
            let pin_id = PinId(dec.get_u64().map_err(bin_err)?);
            let extra_count =
                get_bounded_len(&mut dec, MAX_UPGRADE_PINS, 8, "os_desc extra_pin_ids")?;
            let mut extra_pin_ids = Vec::with_capacity(extra_count);
            for _ in 0..extra_count {
                extra_pin_ids.push(PinId(dec.get_u64().map_err(bin_err)?));
            }
            let mapping = TransientMapId(dec.get_u64().map_err(bin_err)?);
            let owner_count = get_bounded_len(&mut dec, MAX_UPGRADE_OWNERS, 8, "os_desc owners")?;
            let mut owners = Vec::with_capacity(owner_count);
            for _ in 0..owner_count {
                owners.push((
                    dec.get_u32().map_err(bin_err)?,
                    dec.get_u32().map_err(bin_err)?,
                ));
            }
            os_desc_pins.push(OsDescPinUpgradeEntry {
                pin_id,
                extra_pin_ids,
                mapping,
                owners,
            });
        }

        let dev_dir = get_bounded_str(&mut dec, "dev_dir")?;

        dec.finish_exact().map_err(bin_err)?;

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
        let pinned_extents = self
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_state();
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

fn bin_err(e: BinError) -> PassthroughError {
    invalid_upgrade(e.to_string())
}

// ---------------------------------------------------------------------------
// Bounded wire helpers for NvidiaUpgradeState
// ---------------------------------------------------------------------------

fn put_bounded_len(
    enc: &mut BinWriter,
    n: usize,
    cap: usize,
    label: &str,
) -> Result<(), PassthroughError> {
    if n > cap {
        return Err(invalid_upgrade(format!(
            "upgrade state {label} length {n} exceeds cap {cap}"
        )));
    }
    let n32 = u32::try_from(n)
        .map_err(|_| invalid_upgrade(format!("upgrade state {label} length overflows u32")))?;
    enc.put_u32(n32);
    Ok(())
}

fn put_bounded_str(enc: &mut BinWriter, s: &str, label: &str) -> Result<(), PassthroughError> {
    put_bounded_len(enc, s.len(), MAX_UPGRADE_STR_BYTES, label)?;
    enc.put_bytes(s.as_bytes());
    Ok(())
}

fn get_bounded_len(
    dec: &mut BinReader<'_>,
    cap: usize,
    min_item_bytes: usize,
    label: &str,
) -> Result<usize, PassthroughError> {
    let n = dec.get_u32().map_err(bin_err)? as usize;
    if n > cap {
        return Err(invalid_upgrade(format!(
            "upgrade state {label} length {n} exceeds cap {cap}"
        )));
    }
    if n.checked_mul(min_item_bytes)
        .is_none_or(|need| need > dec.remaining())
    {
        return Err(invalid_upgrade(format!(
            "upgrade state {label} length {n} requires more than remaining {} byte(s)",
            dec.remaining()
        )));
    }
    Ok(n)
}

fn get_bounded_str(dec: &mut BinReader<'_>, label: &str) -> Result<String, PassthroughError> {
    let n = get_bounded_len(dec, MAX_UPGRADE_STR_BYTES, 1, label)?;
    let raw = dec.get_slice(n).map_err(bin_err)?;
    let s = std::str::from_utf8(raw)
        .map_err(|_| invalid_upgrade(format!("non-UTF-8 string in {label}")))?;
    Ok(s.to_owned())
}

fn encode_assigned_gpu(enc: &mut BinWriter, gpu: &AssignedGpu) -> Result<(), PassthroughError> {
    enc.put_u32(gpu.virtual_index);
    enc.put_u32(gpu.virtual_gpu_id);
    enc.put_u32(gpu.host_minor);
    enc.put_u32(gpu.host_gpu_id);
    enc.put_u32(gpu.pci_domain);
    enc.put_u8(gpu.pci_bus);
    enc.put_u8(gpu.pci_slot);
    enc.put_u8(gpu.pci_function);
    enc.put_u16(gpu.pci_vendor_id);
    enc.put_u16(gpu.pci_device_id);
    put_bounded_str(enc, &gpu.model_name, "model_name")?;
    put_bounded_str(enc, &gpu.driver_version, "driver_version")?;
    enc.put_bytes(&gpu.host_uuid.0);
    enc.put_u64(gpu.total_vram_bytes);
    match &gpu.mig_slice {
        None => enc.put_u8(0),
        Some(m) => {
            enc.put_u8(1);
            enc.put_u32(m.gi_id);
            enc.put_u32(m.ci_id);
            enc.put_u32(m.gi_cap_minor);
            enc.put_u32(m.ci_cap_minor);
            put_bounded_str(enc, &m.slice_profile, "slice_profile")?;
            enc.put_bytes(&m.mig_uuid.0);
            enc.put_u64(m.memory_bytes);
        }
    }
    enc.put_bytes(&gpu.guest_uuid.0);
    match gpu.guest_pci {
        None => enc.put_u8(0),
        Some(p) => {
            enc.put_u8(1);
            enc.put_u32(p.domain);
            enc.put_u8(p.bus);
            enc.put_u8(p.slot);
            enc.put_u8(p.function);
        }
    }
    Ok(())
}

fn decode_assigned_gpu(dec: &mut BinReader<'_>) -> Result<AssignedGpu, PassthroughError> {
    let virtual_index = dec.get_u32().map_err(bin_err)?;
    let virtual_gpu_id = dec.get_u32().map_err(bin_err)?;
    let host_minor = dec.get_u32().map_err(bin_err)?;
    let host_gpu_id = dec.get_u32().map_err(bin_err)?;
    let pci_domain = dec.get_u32().map_err(bin_err)?;
    let pci_bus = dec.get_u8().map_err(bin_err)?;
    let pci_slot = dec.get_u8().map_err(bin_err)?;
    let pci_function = dec.get_u8().map_err(bin_err)?;
    let pci_vendor_id = dec.get_u16().map_err(bin_err)?;
    let pci_device_id = dec.get_u16().map_err(bin_err)?;
    let model_name = get_bounded_str(dec, "model_name")?;
    let driver_version = get_bounded_str(dec, "driver_version")?;
    let host_uuid = GpuUuid(dec.get_exact::<16>().map_err(bin_err)?);
    let total_vram_bytes = dec.get_u64().map_err(bin_err)?;
    let mig_slice = match dec.get_u8().map_err(bin_err)? {
        0 => None,
        1 => Some(MigSliceAssignment {
            gi_id: dec.get_u32().map_err(bin_err)?,
            ci_id: dec.get_u32().map_err(bin_err)?,
            gi_cap_minor: dec.get_u32().map_err(bin_err)?,
            ci_cap_minor: dec.get_u32().map_err(bin_err)?,
            slice_profile: get_bounded_str(dec, "slice_profile")?,
            mig_uuid: GpuUuid(dec.get_exact::<16>().map_err(bin_err)?),
            memory_bytes: dec.get_u64().map_err(bin_err)?,
        }),
        tag => return Err(invalid_upgrade(format!("invalid mig_slice tag {tag}"))),
    };
    let guest_uuid = GpuUuid(dec.get_exact::<16>().map_err(bin_err)?);
    let guest_pci = match dec.get_u8().map_err(bin_err)? {
        0 => None,
        1 => Some(PciLocation {
            domain: dec.get_u32().map_err(bin_err)?,
            bus: dec.get_u8().map_err(bin_err)?,
            slot: dec.get_u8().map_err(bin_err)?,
            function: dec.get_u8().map_err(bin_err)?,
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

fn encode_passthrough_fd(enc: &mut BinWriter, fd: &PassthroughFd) {
    enc.put_u32(fd.guest_fd.0);
    enc.put_u32(fd.broker_fd.0);
    match fd.device_kind {
        VirtualDeviceKind::NvidiaCtl => enc.put_u8(0),
        VirtualDeviceKind::NvidiaGpu { virtual_minor } => {
            enc.put_u8(1);
            enc.put_u32(virtual_minor);
        }
        VirtualDeviceKind::NvidiaUvm => enc.put_u8(2),
        VirtualDeviceKind::NvidiaCaps { cap_minor } => {
            enc.put_u8(3);
            enc.put_u32(cap_minor);
        }
        VirtualDeviceKind::Custom {
            kind_id,
            virtual_minor,
        } => {
            enc.put_u8(4);
            enc.put_u32(kind_id);
            enc.put_u32(virtual_minor);
        }
    }
    enc.put_u32(fd.virtual_minor);
    enc.put_u32(fd.capabilities.0);
    enc.put_u32(fd.open_flags);
    enc.put_bool(fd.non_savable);
    enc.put_bool(fd.uvm_mappings_untracked);
}

fn decode_passthrough_fd(dec: &mut BinReader<'_>) -> Result<PassthroughFd, PassthroughError> {
    let guest_fd = GuestFd(dec.get_u32().map_err(bin_err)?);
    let broker_fd = BrokerFdId(dec.get_u32().map_err(bin_err)?);
    let device_kind = match dec.get_u8().map_err(bin_err)? {
        0 => VirtualDeviceKind::NvidiaCtl,
        1 => VirtualDeviceKind::NvidiaGpu {
            virtual_minor: dec.get_u32().map_err(bin_err)?,
        },
        2 => VirtualDeviceKind::NvidiaUvm,
        3 => VirtualDeviceKind::NvidiaCaps {
            cap_minor: dec.get_u32().map_err(bin_err)?,
        },
        4 => VirtualDeviceKind::Custom {
            kind_id: dec.get_u32().map_err(bin_err)?,
            virtual_minor: dec.get_u32().map_err(bin_err)?,
        },
        tag => return Err(invalid_upgrade(format!("invalid device_kind tag {tag}"))),
    };
    let virtual_minor = dec.get_u32().map_err(bin_err)?;
    let capabilities = CapabilityMask(dec.get_u32().map_err(bin_err)?);
    let open_flags = dec.get_u32().map_err(bin_err)?;
    let non_savable = dec.get_bool().map_err(bin_err)?;
    let uvm_mappings_untracked = dec.get_bool().map_err(bin_err)?;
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
    enc: &mut BinWriter,
    snap: &RmObjectTreeSnapshot,
) -> Result<(), PassthroughError> {
    enc.put_u64(snap.total_device_vram_bytes);
    enc.put_u64(snap.total_uvm_bytes);
    put_bounded_len(enc, snap.entries.len(), MAX_UPGRADE_OBJECTS, "object_tree")?;
    for e in &snap.entries {
        enc.put_u32(e.client.0);
        enc.put_u32(e.object.0);
        match e.parent {
            None => enc.put_u8(0),
            Some(p) => {
                enc.put_u8(1);
                enc.put_u32(p.0);
            }
        }
        encode_rm_kind(enc, e.kind);
        put_bounded_len(enc, e.extra_deps.len(), MAX_UPGRADE_DEPS, "extra_deps")?;
        for &(dc, dobj) in &e.extra_deps {
            enc.put_u32(dc.0);
            enc.put_u32(dobj.0);
        }
    }
    Ok(())
}

fn decode_object_tree(dec: &mut BinReader<'_>) -> Result<RmObjectTreeSnapshot, PassthroughError> {
    let total_device_vram_bytes = dec.get_u64().map_err(bin_err)?;
    let total_uvm_bytes = dec.get_u64().map_err(bin_err)?;
    let count = get_bounded_len(dec, MAX_UPGRADE_OBJECTS, 14, "object_tree")?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let client = RmClientHandle(dec.get_u32().map_err(bin_err)?);
        let object = RmObjectHandle(dec.get_u32().map_err(bin_err)?);
        let parent = match dec.get_u8().map_err(bin_err)? {
            0 => None,
            1 => Some(RmObjectHandle(dec.get_u32().map_err(bin_err)?)),
            tag => return Err(invalid_upgrade(format!("invalid parent tag {tag}"))),
        };
        let kind = decode_rm_kind(dec)?;
        let dep_count = get_bounded_len(dec, MAX_UPGRADE_DEPS, 8, "extra_deps")?;
        let mut extra_deps = Vec::with_capacity(dep_count);
        for _ in 0..dep_count {
            extra_deps.push((
                RmClientHandle(dec.get_u32().map_err(bin_err)?),
                RmObjectHandle(dec.get_u32().map_err(bin_err)?),
            ));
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

fn encode_rm_kind(enc: &mut BinWriter, kind: RmObjectKind) {
    match kind {
        RmObjectKind::RootClient => enc.put_u8(0),
        RmObjectKind::Device { virtual_gpu_index } => {
            enc.put_u8(1);
            enc.put_u32(virtual_gpu_index);
        }
        RmObjectKind::SubDevice { virtual_gpu_index } => {
            enc.put_u8(2);
            enc.put_u32(virtual_gpu_index);
        }
        RmObjectKind::ComputeContext => enc.put_u8(3),
        RmObjectKind::DeviceMemory { bytes } => {
            enc.put_u8(4);
            enc.put_u64(bytes);
        }
        RmObjectKind::HostPinnedMemory { pin_id } => {
            enc.put_u8(5);
            enc.put_u64(pin_id.0);
        }
        RmObjectKind::UvmAllocation { bytes } => {
            enc.put_u8(6);
            enc.put_u64(bytes);
        }
        RmObjectKind::GraphicsContext => enc.put_u8(7),
        RmObjectKind::VideoContext => enc.put_u8(8),
        RmObjectKind::MigPartitionRef { gi_id, ci_id } => {
            enc.put_u8(9);
            enc.put_u32(gi_id);
            enc.put_u32(ci_id);
        }
        RmObjectKind::ImexSession => enc.put_u8(10),
        RmObjectKind::ShareableExportHandle => enc.put_u8(11),
        RmObjectKind::MulticastObject => enc.put_u8(12),
        RmObjectKind::EventOsDescriptor { broker_fd } => {
            enc.put_u8(13);
            enc.put_u32(broker_fd.0);
        }
        RmObjectKind::MiscNonRestorable { class_id } => {
            enc.put_u8(14);
            enc.put_u32(class_id);
        }
    }
}

fn decode_rm_kind(dec: &mut BinReader<'_>) -> Result<RmObjectKind, PassthroughError> {
    match dec.get_u8().map_err(bin_err)? {
        0 => Ok(RmObjectKind::RootClient),
        1 => Ok(RmObjectKind::Device {
            virtual_gpu_index: dec.get_u32().map_err(bin_err)?,
        }),
        2 => Ok(RmObjectKind::SubDevice {
            virtual_gpu_index: dec.get_u32().map_err(bin_err)?,
        }),
        3 => Ok(RmObjectKind::ComputeContext),
        4 => Ok(RmObjectKind::DeviceMemory {
            bytes: dec.get_u64().map_err(bin_err)?,
        }),
        5 => Ok(RmObjectKind::HostPinnedMemory {
            pin_id: PinId(dec.get_u64().map_err(bin_err)?),
        }),
        6 => Ok(RmObjectKind::UvmAllocation {
            bytes: dec.get_u64().map_err(bin_err)?,
        }),
        7 => Ok(RmObjectKind::GraphicsContext),
        8 => Ok(RmObjectKind::VideoContext),
        9 => Ok(RmObjectKind::MigPartitionRef {
            gi_id: dec.get_u32().map_err(bin_err)?,
            ci_id: dec.get_u32().map_err(bin_err)?,
        }),
        10 => Ok(RmObjectKind::ImexSession),
        11 => Ok(RmObjectKind::ShareableExportHandle),
        12 => Ok(RmObjectKind::MulticastObject),
        13 => Ok(RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(dec.get_u32().map_err(bin_err)?),
        }),
        14 => Ok(RmObjectKind::MiscNonRestorable {
            class_id: dec.get_u32().map_err(bin_err)?,
        }),
        tag => Err(invalid_upgrade(format!("invalid RmObjectKind tag {tag}"))),
    }
}

fn encode_pinned_snapshot(
    enc: &mut BinWriter,
    snap: &PinnedExtentSnapshot,
) -> Result<(), PassthroughError> {
    enc.put_u64(snap.next_pin_id);
    put_bounded_len(enc, snap.pins.len(), MAX_UPGRADE_PINS, "pinned_extents")?;
    for p in &snap.pins {
        enc.put_u64(p.id.0);
        enc.put_u32(p.owner_fd.0);
        enc.put_u64(p.address_space.0);
        enc.put_u64(p.guest_range.start);
        enc.put_u64(p.guest_range.len);
        enc.put_u64(p.extent.region.0);
        enc.put_u64(p.extent.offset);
        enc.put_u64(p.extent.len);
        match p.rm_owner {
            None => enc.put_u8(0),
            Some((c, o)) => {
                enc.put_u8(1);
                enc.put_u32(c);
                enc.put_u32(o);
            }
        }
    }
    Ok(())
}

fn decode_pinned_snapshot(
    dec: &mut BinReader<'_>,
) -> Result<PinnedExtentSnapshot, PassthroughError> {
    let next_pin_id = dec.get_u64().map_err(bin_err)?;
    let count = get_bounded_len(dec, MAX_UPGRADE_PINS, 61, "pinned_extents")?;
    let mut pins = Vec::with_capacity(count);
    for _ in 0..count {
        let id = PinId(dec.get_u64().map_err(bin_err)?);
        let owner_fd = BrokerFdId(dec.get_u32().map_err(bin_err)?);
        let address_space = AddressSpaceId(dec.get_u64().map_err(bin_err)?);
        let guest_start = dec.get_u64().map_err(bin_err)?;
        let guest_len = dec.get_u64().map_err(bin_err)?;
        let region = RegionId(dec.get_u64().map_err(bin_err)?);
        let offset = dec.get_u64().map_err(bin_err)?;
        let ext_len = dec.get_u64().map_err(bin_err)?;
        let rm_owner = match dec.get_u8().map_err(bin_err)? {
            0 => None,
            1 => Some((
                dec.get_u32().map_err(bin_err)?,
                dec.get_u32().map_err(bin_err)?,
            )),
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
    Ok(PinnedExtentSnapshot { next_pin_id, pins })
}
