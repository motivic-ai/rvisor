//! Experimental WSL2 `/dev/dxg` WDDM paravirtualized GPU passthrough driver (`DxgProxy`).
//!
//! Targets Microsoft's Linux `dxgkrnl` driver (`include/uapi/misc/d3dkmthk.h` /
//! `include/misc/d3dkmthk.h` in `microsoft/WSL2-Linux-Kernel`) over the
//! `rvisor-warden-gpuio` per-sandbox device broker with strictly zero `unsafe`
//! code (`#![forbid(unsafe_code)]`).
//!
//! # Architectural Scope (What Can vs. Cannot Be Proxied Across a Broker)
//!
//! In WSL2's `dxgkrnl`:
//! - `dxgk_open()` binds `file->private_data` to `current->tgid` and
//!   `dxgk_ioctl()` returns `-ENOTTY` if invoked from a different TGID.
//!   Because `rvisor-warden-gpuio` both opens `/dev/dxg` and executes all
//!   ioctls in its own process, control/query/lifecycle/escape ioctls work
//!   natively across the broker boundary.
//! - `dxgk_fops` implements **no `.mmap` operation**. Instead, compute/mapping
//!   ioctls (`LX_DXCREATEALLOCATION`, `LX_DXCREATEPAGINGQUEUE`,
//!   `LX_DXCREATESYNCHRONIZATIONOBJECT`, `LX_DXLOCK2`, `LX_DXCREATEHWQUEUE`,
//!   `LX_DXSUBMITCOMMANDTOHWQUEUE`, `LX_CREATENATIVEFENCE`, etc.) invoke
//!   `dxg_map_iospace()` -> `vm_mmap()` + `io_remap_pfn_range()` directly into
//!   the ioctl caller's `current->mm` and return raw CPU virtual addresses
//!   (`fence_cpu_virtual_address`, `data`, `queue_progress_fence_cpu_va`, etc.),
//!   or pin `existing_sysmem` from `current->mm`. Those virtual addresses exist
//!   only in the broker process's `mm_struct`, never in the guest address space.
//!
//! Consequently, `DxgProxy`:
//! 1. **Allows and proxies** control, enumeration, adapter info, VRAM budget,
//!    feature query, device lifecycle, and driver escape ioctls through the
//!    broker's fixed-address shared arena (exercising full nested `__u64`
//!    pointer relocation, multi-adapter LUID isolation, handle ownership
//!    tracking, TOCTOU immunity, and zero-downtime warden upgrades on live
//!    hardware).
//! 2. **Explicitly rejects** all `current->mm`-binding compute/mapping ioctls
//!    fail-closed with [`DxgError::UnsupportedMmBoundIoctl`] (`EOPNOTSUPP`).

mod wire;

pub use wire::*;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;

use crate::passthrough::{BrokerFdId, BrokerTransport, GuestMemory, PassthroughError};

/// Linux `EOVERFLOW` errno returned by `LX_DXENUMADAPTERS3` when a non-null
/// guest buffer is too small (`STATUS_BUFFER_TOO_SMALL -> -EOVERFLOW`).
const EOVERFLOW: Errno = Errno(75);

/// Alignment overhead reserved inside a contiguous `[primary | nested]` arena
/// lease (matches `crate::broker_transport::NESTED_ARENA_ALIGN`).
const NESTED_ARENA_HEADER_RESERVE: usize = 64;

/// Safe allowlisted `d3dddi_escapeflags` bitmask (bits 0..=3 only). Rejects
/// `reserved` (bit 4), `virtual_machine_data` (bit 5), `driver_known_escape`
/// (bit 6), `driver_common_escape` (bit 7), and all upper reserved bits.
const ALLOWED_ESCAPE_FLAGS_MASK: u32 = D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS
    | D3DDDI_ESCAPE_FLAG_DEVICE_STATUS_QUERY
    | D3DDDI_ESCAPE_FLAG_CHANGE_FRAME_LATENCY
    | D3DDDI_ESCAPE_FLAG_NO_ADAPTER_SYNCHRONIZATION;

// ---------------------------------------------------------------------------
// Upgrade State Handover & Host Adapter Discovery
// ---------------------------------------------------------------------------

/// Serializable handle-table snapshot handed over from Warden A to Warden B
/// during a zero-downtime `rvisor-warden-gpuio` `AttachStandby` ->
/// `CommitActive` -> `Detach` live upgrade.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxgUpgradeState {
    /// Live broker-held `/dev/dxg` file descriptor ID, if opened.
    pub broker_fd: Option<BrokerFdId>,
    /// Assigned adapter LUIDs authorized for this sandbox.
    pub assigned_luids: Vec<WinLuid>,
    /// Tracked open adapter handles: `(adapter_handle, luid, refcount)`.
    pub adapters: Vec<(D3dkmtHandle, WinLuid, u32)>,
    /// Tracked open device handles: `(device_handle, parent_adapter_handle)`.
    pub devices: Vec<(D3dkmtHandle, D3dkmtHandle)>,
}

/// Summary of one host `/dev/dxg` adapter returned by [`probe_host_adapters`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostDxgAdapterInfo {
    pub luid: WinLuid,
    pub adapter_type: D3dkmtAdapterType,
    pub driver_version: Option<u32>,
    pub local_vram_budget: u64,
    pub num_sources: u32,
}

/// Privileged host-side helper that enumerates all host `/dev/dxg` adapters
/// through `broker`, queries their adapter type and local VRAM budget, and
/// closes every temporary probe handle before returning.
///
/// Intended for worker placement / test setup so a sandbox's [`DxgProxy`] can
/// be configured with a single assigned `WinLuid`. Never exposed to untrusted
/// guests.
pub fn probe_host_adapters<B: BrokerTransport>(
    broker: &B,
    broker_fd: BrokerFdId,
) -> Result<Vec<HostDxgAdapterInfo>, DxgError> {
    let mut primary = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: D3DKMT_ADAPTERS_MAX as u32,
        reserved: 0,
        adapters: 0,
    }
    .to_bytes();
    let mut nested = vec![0u8; D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN];
    let ret = broker.ioctl_with_nested_arena(
        broker_fd,
        LX_DXENUMADAPTERS3,
        &mut primary,
        D3dkmtEnumAdapters3::ADAPTERS_OFFSET,
        &mut nested,
    )?;
    if ret < 0 {
        return Err(DxgError::Passthrough(PassthroughError::BrokerErrno {
            op: "LX_DXENUMADAPTERS3",
            errno: -ret,
        }));
    }

    let out = D3dkmtEnumAdapters3::from_bytes(&primary)?;
    let count = (out.adapter_count as usize).min(D3DKMT_ADAPTERS_MAX);
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = i * D3dkmtAdapterInfo::WIRE_LEN;
        entries.push(D3dkmtAdapterInfo::from_bytes(
            &nested[off..off + D3dkmtAdapterInfo::WIRE_LEN],
        )?);
    }

    let mut results = Vec::with_capacity(entries.len());
    for entry in &entries {
        if entry.adapter_handle.is_null() {
            continue;
        }
        // Query adapter type (`_KMTQAITYPE_ADAPTERTYPE`).
        let mut qai_primary = D3dkmtQueryAdapterInfo {
            adapter: entry.adapter_handle,
            info_type: KMTQAITYPE_ADAPTERTYPE,
            private_data: 0,
            private_data_size: D3dkmtAdapterType::WIRE_LEN as u32,
            _pad: 0,
        }
        .to_bytes();
        let mut type_buf = [0u8; D3dkmtAdapterType::WIRE_LEN];
        let adapter_type = match broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut qai_primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut type_buf,
        ) {
            Ok(r) if r >= 0 => D3dkmtAdapterType::from_bytes(&type_buf).unwrap_or_default(),
            _ => D3dkmtAdapterType::default(),
        };

        // Query WDDM driver version (`KMTQAITYPE_DRIVERVERSION`).
        let mut drv_primary = D3dkmtQueryAdapterInfo {
            adapter: entry.adapter_handle,
            info_type: KMTQAITYPE_DRIVERVERSION,
            private_data: 0,
            private_data_size: 4,
            _pad: 0,
        }
        .to_bytes();
        let mut drv_buf = [0u8; 4];
        let driver_version = match broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut drv_primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut drv_buf,
        ) {
            Ok(r) if r >= 0 => Some(u32::from_le_bytes(drv_buf)),
            _ => None,
        };

        // Query local VRAM budget (`LX_DXQUERYVIDEOMEMORYINFO`).
        let mut qvmi_buf = D3dkmtQueryVideoMemoryInfo {
            process: 0,
            adapter: entry.adapter_handle,
            memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
            ..Default::default()
        }
        .to_bytes();
        let local_vram_budget =
            match broker.ioctl(broker_fd, LX_DXQUERYVIDEOMEMORYINFO, 0, &mut qvmi_buf) {
                Ok(r) if r >= 0 => D3dkmtQueryVideoMemoryInfo::from_bytes(&qvmi_buf)
                    .map(|q| q.budget)
                    .unwrap_or(0),
                _ => 0,
            };

        results.push(HostDxgAdapterInfo {
            luid: entry.adapter_luid,
            adapter_type,
            driver_version,
            local_vram_budget,
            num_sources: entry.num_sources,
        });
    }

    // Close every temporary adapter handle opened during probing.
    for entry in &entries {
        if !entry.adapter_handle.is_null() {
            let mut close_buf = D3dkmtCloseAdapter {
                adapter_handle: entry.adapter_handle,
            }
            .to_bytes();
            let _ = broker.ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut close_buf);
        }
    }

    Ok(results)
}

// ---------------------------------------------------------------------------
// DxgProxy
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DxgHandleTable {
    /// `adapter_handle -> (luid, refcount)`
    adapters: BTreeMap<D3dkmtHandle, (WinLuid, u32)>,
    /// `device_handle -> parent_adapter_handle`
    devices: BTreeMap<D3dkmtHandle, D3dkmtHandle>,
}

/// Experimental `#![forbid(unsafe_code)]` WSL2 `/dev/dxg` passthrough driver.
///
/// Enforces:
/// - Strict TOCTOU-immune Copy-In -> Validate -> Relocate into Broker Fixed
///   Arena -> Broker Ioctl -> Copy-Out (restoring guest pointer fields so
///   broker VAs never escape into guest memory, and skipping copy-out on error).
/// - Strict multi-adapter LUID isolation (`assigned_luids`), closing any
///   unassigned host adapter handles returned by `LX_DXENUMADAPTERS3`.
/// - Tracked adapter & device handle ownership (forged/foreign/closed handles
///   are rejected before touching the broker).
/// - Explicit `EOPNOTSUPP` fail-closed rejection of `current->mm`-binding
///   compute/mapping ioctls.
/// - Clean state export/import across zero-downtime warden upgrades.
pub struct DxgProxy<B: BrokerTransport> {
    broker: B,
    assigned_luids: Vec<WinLuid>,
    assigned_luid_set: BTreeSet<WinLuid>,
    broker_fd: RwLock<Option<BrokerFdId>>,
    handles: RwLock<DxgHandleTable>,
    dispatched_ioctls: AtomicU64,
}

impl<B: BrokerTransport> DxgProxy<B> {
    /// Creates a new `/dev/dxg` proxy authorized strictly for `assigned_luids`.
    pub fn new(broker: B, assigned_luids: Vec<WinLuid>) -> Self {
        let mut deduped = Vec::with_capacity(assigned_luids.len());
        let mut set = BTreeSet::new();
        for luid in assigned_luids {
            if set.insert(luid) {
                deduped.push(luid);
            }
        }
        Self {
            broker,
            assigned_luids: deduped,
            assigned_luid_set: set,
            broker_fd: RwLock::new(None),
            handles: RwLock::new(DxgHandleTable::default()),
            dispatched_ioctls: AtomicU64::new(0),
        }
    }

    /// Reconstructs a `DxgProxy` in a newly upgraded warden from state exported
    /// by the outgoing warden via [`Self::export_upgrade_state`].
    ///
    /// Validates that:
    /// - `broker_fd` is present whenever any adapters or devices are tracked,
    /// - every tracked adapter handle is non-null, unique, has non-zero
    ///   refcount, and references an authorized LUID, and
    /// - every tracked device handle is non-null, unique, and references a
    ///   tracked parent adapter.
    pub fn from_upgrade_state(broker: B, state: DxgUpgradeState) -> Result<Self, DxgError> {
        if state.broker_fd.is_none() && (!state.adapters.is_empty() || !state.devices.is_empty()) {
            return Err(DxgError::InvalidArgument(
                "upgrade state contains tracked adapters or devices without an open broker_fd"
                    .into(),
            ));
        }
        let proxy = Self::new(broker, state.assigned_luids);
        let mut table = DxgHandleTable::default();
        for (handle, luid, refcount) in state.adapters {
            if handle.is_null() || refcount == 0 {
                return Err(DxgError::InvalidArgument(
                    "upgrade state contains null adapter handle or zero refcount".into(),
                ));
            }
            if !proxy.assigned_luid_set.contains(&luid) {
                return Err(DxgError::PermissionDenied { luid });
            }
            if table.adapters.insert(handle, (luid, refcount)).is_some() {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state contains duplicate adapter handle 0x{:08x}",
                    handle.v
                )));
            }
        }
        for (dev, adapter) in state.devices {
            if dev.is_null() || !table.adapters.contains_key(&adapter) {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state device 0x{:08x} references untracked adapter 0x{:08x}",
                    dev.v, adapter.v
                )));
            }
            if table.devices.insert(dev, adapter).is_some() {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state contains duplicate device handle 0x{:08x}",
                    dev.v
                )));
            }
        }
        *proxy.broker_fd.write().unwrap_or_else(|e| e.into_inner()) = state.broker_fd;
        *proxy.handles.write().unwrap_or_else(|e| e.into_inner()) = table;
        Ok(proxy)
    }

    /// Snapshots the live broker FD, assigned LUIDs, and tracked adapter/device
    /// handles for handover to a standby warden during a live upgrade.
    pub fn export_upgrade_state(&self) -> DxgUpgradeState {
        let broker_fd = *self.broker_fd.read().unwrap_or_else(|e| e.into_inner());
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        let adapters = table
            .adapters
            .iter()
            .map(|(&h, &(luid, rc))| (h, luid, rc))
            .collect();
        let devices = table.devices.iter().map(|(&d, &a)| (d, a)).collect();
        DxgUpgradeState {
            broker_fd,
            assigned_luids: self.assigned_luids.clone(),
            adapters,
            devices,
        }
    }

    /// Returns a reference to the underlying [`BrokerTransport`].
    pub const fn broker(&self) -> &B {
        &self.broker
    }

    /// Consumes the proxy and returns the underlying [`BrokerTransport`]
    /// (for example, to call `GpuioBrokerTransport::detach`).
    pub fn into_broker(self) -> B {
        self.broker
    }

    /// Returns the list of adapter LUIDs assigned to this sandbox.
    pub fn assigned_luids(&self) -> &[WinLuid] {
        &self.assigned_luids
    }

    /// Returns the currently open broker `/dev/dxg` descriptor, if any.
    pub fn broker_fd(&self) -> Option<BrokerFdId> {
        *self.broker_fd.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Total number of `/dev/dxg` ioctls dispatched to the broker.
    pub fn dispatched_ioctl_count(&self) -> u64 {
        self.dispatched_ioctls.load(Ordering::Relaxed)
    }

    /// Number of currently tracked live adapter handles.
    pub fn tracked_adapter_count(&self) -> usize {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .adapters
            .len()
    }

    /// Returns `true` if any live `/dev/dxg` device context handle is open.
    #[must_use]
    pub fn has_active_device_context(&self) -> bool {
        !self
            .handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .is_empty()
    }

    /// Tears down the open `/dev/dxg` broker descriptor and clears all tracked
    /// adapter/device handles for an in-place rollback while preserving
    /// `assigned_luids` and the underlying broker connection.
    ///
    /// Returns `Ok(1)` if an open `/dev/dxg` broker FD was closed, or `Ok(0)` if none was open.
    pub fn reset_for_in_place_rollback(&self) -> Result<usize, DxgError> {
        let fd = self
            .broker_fd
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        {
            let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
            table.adapters.clear();
            table.devices.clear();
        }
        if let Some(broker_fd) = fd {
            self.broker.close_fd(broker_fd)?;
            Ok(1)
        } else {
            Ok(0)
        }
    }

    /// Number of currently tracked live device handles.
    pub fn tracked_device_count(&self) -> usize {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .len()
    }

    /// Returns a snapshot of currently tracked live adapter handles.
    pub fn tracked_adapter_handles(&self) -> Vec<D3dkmtHandle> {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .adapters
            .keys()
            .copied()
            .collect()
    }

    /// Returns a snapshot of currently tracked live device handles.
    pub fn tracked_device_handles(&self) -> Vec<D3dkmtHandle> {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .keys()
            .copied()
            .collect()
    }

    /// Opens `/dev/dxg` inside the broker process and associates it with this proxy.
    pub fn open(&self) -> Result<BrokerFdId, DxgError> {
        let mut slot = self.broker_fd.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = *slot {
            return Ok(existing);
        }
        let bfd = self.broker.open_device(DXG_DEVICE_PATH, DXG_OPEN_RDWR)?;
        *slot = Some(bfd);
        Ok(bfd)
    }

    /// Closes the broker `/dev/dxg` descriptor and clears tracked handles.
    pub fn close(&self) -> Result<(), DxgError> {
        let bfd = self
            .broker_fd
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(DxgError::DeviceNotOpen)?;
        let res = self.broker.close_fd(bfd);
        if res.is_err() {
            *self.broker_fd.write().unwrap_or_else(|e| e.into_inner()) = Some(bfd);
            res?;
        }
        let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
        table.adapters.clear();
        table.devices.clear();
        Ok(())
    }

    /// Maximum nested user buffer length permitted by this proxy & broker.
    fn max_nested_bytes(&self) -> usize {
        MAX_DXG_NESTED_BYTES
            .min(self.broker.arena_capacity())
            .saturating_sub(NESTED_ARENA_HEADER_RESERVE)
    }

    fn require_broker_fd(&self) -> Result<BrokerFdId, DxgError> {
        self.broker_fd().ok_or(DxgError::DeviceNotOpen)
    }

    fn ensure_tracked_adapter(&self, handle: D3dkmtHandle) -> Result<WinLuid, DxgError> {
        if handle.is_null() {
            return Err(DxgError::UnknownAdapterHandle(handle));
        }
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        table
            .adapters
            .get(&handle)
            .map(|&(luid, _)| luid)
            .ok_or(DxgError::UnknownAdapterHandle(handle))
    }

    fn ensure_tracked_device_for_adapter(
        &self,
        device: D3dkmtHandle,
        adapter: D3dkmtHandle,
    ) -> Result<(), DxgError> {
        if device.is_null() {
            return Err(DxgError::UnknownDeviceHandle(device));
        }
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        match table.devices.get(&device) {
            Some(&parent) if parent == adapter => Ok(()),
            _ => Err(DxgError::UnknownDeviceHandle(device)),
        }
    }

    fn register_adapter(&self, handle: D3dkmtHandle, luid: WinLuid) {
        if handle.is_null() {
            return;
        }
        let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
        table
            .adapters
            .entry(handle)
            .and_modify(|(_, rc)| *rc = rc.saturating_add(1))
            .or_insert((luid, 1));
    }

    fn close_host_adapter_best_effort(&self, broker_fd: BrokerFdId, handle: D3dkmtHandle) {
        if handle.is_null() {
            return;
        }
        let mut close_buf = D3dkmtCloseAdapter {
            adapter_handle: handle,
        }
        .to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .broker
            .ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut close_buf);
    }

    fn destroy_host_device_best_effort(&self, broker_fd: BrokerFdId, device: D3dkmtHandle) {
        if device.is_null() {
            return;
        }
        let mut destroy_buf = D3dkmtDestroyDevice { device }.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .broker
            .ioctl(broker_fd, LX_DXDESTROYDEVICE, 0, &mut destroy_buf);
    }

    /// Dispatches a guest `/dev/dxg` ioctl against untrusted `guest_mem` at
    /// `guest_param_addr`.
    ///
    /// - Enforces strict TOCTOU-immune single copy-in, validation, broker
    ///   fixed-arena staging, and sanitized copy-out (never leaking broker VAs).
    /// - Rejects `current->mm`-binding compute/mapping ioctls fail-closed with
    ///   [`DxgError::UnsupportedMmBoundIoctl`] (`EOPNOTSUPP`).
    pub fn ioctl<M: GuestMemory>(
        &self,
        request: u64,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Explicit fail-closed rejection of `current->mm`-binding compute/mapping ioctls
        // BEFORE reading guest memory or touching the broker.
        if let Some(name) = mm_bound_compute_ioctl_name(request) {
            return Err(DxgError::UnsupportedMmBoundIoctl { request, name });
        }

        let broker_fd = self.require_broker_fd()?;

        match request {
            LX_DXENUMADAPTERS3 => {
                self.handle_enum_adapters3(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXOPENADAPTERFROMLUID => {
                self.handle_open_adapter_from_luid(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXCLOSEADAPTER => self.handle_close_adapter(broker_fd, guest_param_addr, guest_mem),
            LX_DXCREATEDEVICE => self.handle_create_device(broker_fd, guest_param_addr, guest_mem),
            LX_DXDESTROYDEVICE => {
                self.handle_destroy_device(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXQUERYADAPTERINFO => {
                self.handle_query_adapter_info(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXQUERYVIDEOMEMORYINFO => {
                self.handle_query_video_memory_info(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXESCAPE => self.handle_escape(broker_fd, guest_param_addr, guest_mem),
            LX_ISFEATUREENABLED => {
                self.handle_is_feature_enabled(broker_fd, guest_param_addr, guest_mem)
            }
            _ => Err(DxgError::UnsupportedIoctl { request }),
        }
    }

    fn handle_enum_adapters3<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Stage 1: Copy-In primary struct ONCE from guest memory.
        let mut raw = [0u8; D3dkmtEnumAdapters3::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtEnumAdapters3::from_bytes(&raw)?;

        // Guard against unbounded counts & integer overflow on `adapter_count * 20`.
        let guest_cap = req.adapter_count as usize;
        if req.adapters != 0 {
            if guest_cap > D3DKMT_ADAPTERS_MAX {
                return Err(DxgError::NestedBufferTooLarge {
                    len: guest_cap.saturating_mul(D3dkmtAdapterInfo::WIRE_LEN),
                    max: D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN,
                });
            }
            if guest_cap.checked_mul(D3dkmtAdapterInfo::WIRE_LEN).is_none() {
                return Err(DxgError::InvalidArgument(
                    "LX_DXENUMADAPTERS3 adapter_count byte length overflow".into(),
                ));
            }
        }

        // Query host driver with a bounded staging buffer (`D3DKMT_ADAPTERS_MAX`)
        // so we can filter strictly to `assigned_luids` without leaking host
        // adapter counts or failing when `guest_cap < host_total`.
        let mut host_primary = D3dkmtEnumAdapters3 {
            filter: req.filter,
            adapter_count: D3DKMT_ADAPTERS_MAX as u32,
            reserved: 0,
            adapters: 0,
        }
        .to_bytes();
        let mut host_nested = vec![0u8; D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN];

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXENUMADAPTERS3,
            &mut host_primary,
            D3dkmtEnumAdapters3::ADAPTERS_OFFSET,
            &mut host_nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        let host_out = D3dkmtEnumAdapters3::from_bytes(&host_primary)?;
        let returned_count = (host_out.adapter_count as usize).min(D3DKMT_ADAPTERS_MAX);

        let mut allowed = Vec::new();
        for i in 0..returned_count {
            let off = i * D3dkmtAdapterInfo::WIRE_LEN;
            let entry = D3dkmtAdapterInfo::from_bytes(
                &host_nested[off..off + D3dkmtAdapterInfo::WIRE_LEN],
            )?;
            if entry.adapter_handle.is_null() {
                continue;
            }
            if self.assigned_luid_set.contains(&entry.adapter_luid) {
                allowed.push(entry);
            } else {
                // Immediately close every filtered-out host adapter handle so the
                // broker never leaks handles to unassigned host GPUs.
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
        }

        // Preserve guest's original `adapters` pointer field in every response!
        let guest_out = D3dkmtEnumAdapters3 {
            filter: req.filter,
            adapter_count: allowed.len() as u32,
            reserved: 0,
            adapters: req.adapters,
        };

        // Count-only query (`adapters == 0`): close all opened handles so none
        // leak, report ONLY the assigned adapter count, and return `Ok(0)`.
        if req.adapters == 0 {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            return Ok(ret);
        }

        // Non-null guest buffer too small (`guest_cap < allowed.len()`):
        // close all opened handles, write required `adapter_count`, leave guest
        // `adapters` array untouched, and return `-EOVERFLOW` (`-75`), matching
        // WSL2 `dxgkrnl`'s `STATUS_BUFFER_TOO_SMALL -> -EOVERFLOW`.
        if guest_cap < allowed.len() {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            return Ok(-EOVERFLOW.raw());
        }

        // Copy allowed adapter entries and primary struct to guest memory;
        // if guest memory faults, close every newly opened handle so none leak.
        let mut guest_entries = vec![0u8; allowed.len() * D3dkmtAdapterInfo::WIRE_LEN];
        for (idx, entry) in allowed.iter().enumerate() {
            let off = idx * D3dkmtAdapterInfo::WIRE_LEN;
            guest_entries[off..off + D3dkmtAdapterInfo::WIRE_LEN]
                .copy_from_slice(&entry.to_bytes());
        }
        let copy_res = (|| -> Result<(), PassthroughError> {
            if !guest_entries.is_empty() {
                guest_mem.write_bytes(req.adapters, &guest_entries)?;
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            Ok(())
        })();
        if let Err(err) = copy_res {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            return Err(err.into());
        }

        // Register all returned allowed adapter handles in our ownership table.
        for entry in &allowed {
            self.register_adapter(entry.adapter_handle, entry.adapter_luid);
        }
        Ok(ret)
    }

    fn handle_open_adapter_from_luid<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let mut req = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)?;

        // Enforce LUID allowlist strictly BEFORE touching the broker.
        if !self.assigned_luid_set.contains(&req.adapter_luid) {
            return Err(DxgError::PermissionDenied {
                luid: req.adapter_luid,
            });
        }
        req.adapter_handle = D3dkmtHandle::NULL;
        let mut buf = req.to_bytes();

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXOPENADAPTERFROMLUID, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtOpenAdapterFromLuid::from_bytes(&buf)?;
        if let Err(err) = guest_mem.write_bytes(guest_param_addr, &out.to_bytes()) {
            self.close_host_adapter_best_effort(broker_fd, out.adapter_handle);
            return Err(err.into());
        }
        self.register_adapter(out.adapter_handle, req.adapter_luid);
        Ok(ret)
    }

    fn handle_close_adapter<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtCloseAdapter::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtCloseAdapter::from_bytes(&raw)?;

        // Atomically reserve/remove handle ownership before broker dispatch to
        // prevent concurrent use-after-close, restoring cleanly on broker failure.
        let removed_state = {
            let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
            let Some(&(luid, rc)) = table.adapters.get(&req.adapter_handle) else {
                return Err(DxgError::UnknownAdapterHandle(req.adapter_handle));
            };
            if rc > 1 {
                table.adapters.insert(req.adapter_handle, (luid, rc - 1));
                (luid, Vec::new())
            } else {
                table.adapters.remove(&req.adapter_handle);
                let child_devs: Vec<D3dkmtHandle> = table
                    .devices
                    .iter()
                    .filter_map(|(&d, &a)| (a == req.adapter_handle).then_some(d))
                    .collect();
                for d in &child_devs {
                    table.devices.remove(d);
                }
                (luid, child_devs)
            }
        };

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let res = self.broker.ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut buf);
        match res {
            Ok(ret) if ret >= 0 => {
                guest_mem.write_bytes(guest_param_addr, &buf)?;
                Ok(ret)
            }
            other => {
                let (luid, child_devs) = removed_state;
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if self.broker_fd() == Some(broker_fd) {
                    // Increment refcount by 1 rather than overwriting with a stale
                    // `orig_rc` so concurrent opens/closes are preserved accurately.
                    table
                        .adapters
                        .entry(req.adapter_handle)
                        .and_modify(|(_, c)| *c = c.saturating_add(1))
                        .or_insert((luid, 1));
                    for d in child_devs {
                        table.devices.insert(d, req.adapter_handle);
                    }
                }
                drop(table);
                Ok(other?)
            }
        }
    }

    fn handle_create_device<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtCreateDevice::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let mut req = D3dkmtCreateDevice::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;

        // Reject legacy WDDM 1.0 user-pointer fields so no raw guest pointer can
        // ever reach `dxgkrnl`.
        if req.command_buffer != 0
            || req.command_buffer_size != 0
            || req.allocation_list != 0
            || req.allocation_list_size != 0
            || req.patch_location_list != 0
            || req.patch_location_list_size != 0
        {
            return Err(DxgError::InvalidArgument(
                "LX_DXCREATEDEVICE legacy pointer fields must be zero".into(),
            ));
        }

        req.device = D3dkmtHandle::NULL;
        req.reserved = 0;
        req.reserved1 = 0;
        req.reserved2 = 0;
        req.reserved3 = 0;
        let mut buf = req.to_bytes();

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXCREATEDEVICE, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtCreateDevice::from_bytes(&buf)?;
        if !out.device.is_null() {
            // Re-verify the parent adapter is still tracked before inserting
            // `(out.device, req.adapter)` so a concurrent `LX_DXCLOSEADAPTER`
            // can never leave an orphan device in the handle table.
            let inserted = {
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if table.adapters.contains_key(&req.adapter) {
                    table.devices.insert(out.device, req.adapter);
                    true
                } else {
                    false
                }
            };
            if !inserted {
                self.destroy_host_device_best_effort(broker_fd, out.device);
                return Err(DxgError::UnknownAdapterHandle(req.adapter));
            }
        }
        if let Err(err) = guest_mem.write_bytes(guest_param_addr, &out.to_bytes()) {
            if !out.device.is_null() {
                self.handles
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .devices
                    .remove(&out.device);
                self.destroy_host_device_best_effort(broker_fd, out.device);
            }
            return Err(err.into());
        }
        Ok(ret)
    }

    fn handle_destroy_device<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtDestroyDevice::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtDestroyDevice::from_bytes(&raw)?;

        let parent_adapter = {
            let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
            table
                .devices
                .remove(&req.device)
                .ok_or(DxgError::UnknownDeviceHandle(req.device))?
        };

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let res = self
            .broker
            .ioctl(broker_fd, LX_DXDESTROYDEVICE, 0, &mut buf);
        match res {
            Ok(ret) if ret >= 0 => {
                guest_mem.write_bytes(guest_param_addr, &buf)?;
                Ok(ret)
            }
            other => {
                // Only restore `(req.device, parent_adapter)` if `parent_adapter`
                // is still tracked; otherwise drop the orphan entry so
                // `export_upgrade_state` -> `from_upgrade_state` never fails.
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if table.adapters.contains_key(&parent_adapter) {
                    table.devices.insert(req.device, parent_adapter);
                }
                Ok(other?)
            }
        }
    }

    fn handle_query_adapter_info<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Stage 1: Copy-In primary struct ONCE from guest memory.
        let mut raw = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtQueryAdapterInfo::from_bytes(&raw)?;

        // Stage 2: Validate tracked handle & nested buffer cap BEFORE broker dispatch.
        self.ensure_tracked_adapter(req.adapter)?;
        let nested_len = req.private_data_size as usize;
        let max_nested = self.max_nested_bytes();
        if nested_len > max_nested {
            return Err(DxgError::NestedBufferTooLarge {
                len: nested_len,
                max: max_nested,
            });
        }
        if nested_len > 0 && req.private_data == 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXQUERYADAPTERINFO null private_data with non-zero size".into(),
            ));
        }

        let orig_guest_ptr = req.private_data;
        let mut nested = vec![0u8; nested_len];
        if nested_len > 0 {
            guest_mem.read_bytes(orig_guest_ptr, &mut nested)?;
        }

        // Stage 3: Stage `[primary | aligned_nested]` in fixed broker arena and dispatch.
        let mut primary = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        // Stage 4: Restore guest's original `private_data` pointer (defense-in-depth
        // against broker VA leakage) and copy-out sanitized buffers.
        let mut out = D3dkmtQueryAdapterInfo::from_bytes(&primary)?;
        out.private_data = orig_guest_ptr;
        if nested_len > 0 {
            guest_mem.write_bytes(orig_guest_ptr, &nested)?;
        }
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_query_video_memory_info<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtQueryVideoMemoryInfo::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtQueryVideoMemoryInfo::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;
        if req.process != 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXQUERYVIDEOMEMORYINFO cross-process query (process != 0) is forbidden".into(),
            ));
        }
        if req.memory_segment_group > D3DKMT_MEMORY_SEGMENT_GROUP_NON_LOCAL {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXQUERYVIDEOMEMORYINFO invalid memory_segment_group {}",
                req.memory_segment_group
            )));
        }

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXQUERYVIDEOMEMORYINFO, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtQueryVideoMemoryInfo::from_bytes(&buf)?;
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_escape<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtEscape::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtEscape::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;
        if !req.device.is_null() {
            self.ensure_tracked_device_for_adapter(req.device, req.adapter)?;
        }
        if !req.context.is_null() {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE with non-null context handle is unsupported".into(),
            ));
        }

        // Allowlist ONLY `_D3DKMT_ESCAPE_DRIVERPRIVATE` (0) and strictly forbid
        // `driver_known_escape` (bit 6, which causes `dxgkrnl` to dereference
        // raw embedded user pointers in `d3dddi_buildtestcommandbuffer` inside
        // the broker's address space) as well as all unknown/reserved flag bits.
        if req.escape_type != D3DKMT_ESCAPE_DRIVERPRIVATE {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXESCAPE escape_type {} is forbidden (only D3DKMT_ESCAPE_DRIVERPRIVATE is allowed)",
                req.escape_type
            )));
        }
        if (req.flags & D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE) != 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE driver_known_escape flag (1 << 6) is forbidden".into(),
            ));
        }
        if (req.flags & !ALLOWED_ESCAPE_FLAGS_MASK) != 0 {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXESCAPE contains disallowed or reserved flags 0x{:08x}",
                req.flags
            )));
        }

        let nested_len = req.priv_drv_data_size as usize;
        let max_nested = self.max_nested_bytes();
        if nested_len > max_nested {
            return Err(DxgError::NestedBufferTooLarge {
                len: nested_len,
                max: max_nested,
            });
        }
        if nested_len > 0 && req.priv_drv_data == 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE null priv_drv_data with non-zero size".into(),
            ));
        }

        let orig_guest_ptr = req.priv_drv_data;
        let mut nested = vec![0u8; nested_len];
        if nested_len > 0 {
            guest_mem.read_bytes(orig_guest_ptr, &mut nested)?;
        }

        let mut primary = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXESCAPE,
            &mut primary,
            D3dkmtEscape::PRIV_DRV_DATA_OFFSET,
            &mut nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        let mut out = D3dkmtEscape::from_bytes(&primary)?;
        out.priv_drv_data = orig_guest_ptr;
        if nested_len > 0 {
            guest_mem.write_bytes(orig_guest_ptr, &nested)?;
        }
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_is_feature_enabled<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtIsFeatureEnabled::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtIsFeatureEnabled::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_ISFEATUREENABLED, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtIsFeatureEnabled::from_bytes(&buf)?;
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }
}
