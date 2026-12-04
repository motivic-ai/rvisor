//! Deterministic mock NVIDIA device broker & host driver for testing without
//! physical host GPUs.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use rvisor_kernel_core::{ExtentRun, Prot};

use crate::passthrough::{
    BrokerFdId, BrokerTransport, PassthroughError, PollNotifier, TransientMapId, TransientMapping,
};

use super::policy::extract_frontend_nr;
use super::types::{
    HostGpuConfig, MigSliceAssignment, NV_CTRL_CMD_CHECKPOINT_LOCK, NV_CTRL_CMD_CHECKPOINT_RESTORE,
    NV_CTRL_CMD_CHECKPOINT_SAVE, NV_CTRL_CMD_CHECKPOINT_UNLOCK, NV_ESC_CARD_INFO, NV_ESC_RM_ALLOC,
    NV_ESC_RM_CONTROL, NV_ESC_RM_FREE, NV_MAX_DEVICES, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
    NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID, NV0000_CTRL_GPU_INVALID_ID,
    NV2080_CTRL_CMD_GPU_GET_PARTITIONS, Nv0000GpuIdInfoV2, Nv0000GpuUuidParams, NvCardInfoEntry,
    NvMigPartitionEntry, NvRmAllocParams, NvRmControlHeader, NvRmFreeParams, UVM_ALLOC_MANAGED,
    UVM_FREE_MANAGED, UVM_INITIALIZE, UvmInitializeParams, UvmManagedAllocParams,
};

/// [`MockNvidiaBroker`] notification state: a sequence bumped per injected event and a
/// closed flag set when the mock is dropped.
#[derive(Default)]
struct MockPollNotify {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
}

impl MockPollNotify {
    fn update(&self, f: impl FnOnce(&mut (u64, bool))) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.cv.notify_all();
    }
}

struct MockPollNotifier {
    shared: Arc<MockPollNotify>,
    seen: u64,
}

impl PollNotifier for MockPollNotifier {
    fn wait(&mut self) -> bool {
        let guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self
            .shared
            .cv
            .wait_while(guard, |(seq, closed)| *seq == self.seen && !*closed)
            .unwrap_or_else(|e| e.into_inner());
        self.seen = guard.0;
        !guard.1
    }
}

/// Recorded audit entry of one ioctl received by [`MockNvidiaBroker`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedBrokerIoctl {
    pub broker_fd: BrokerFdId,
    pub request: u64,
    pub arena_offset: u64,
    pub input_bytes: Vec<u8>,
}

/// Optional validator hook invoked inside [`MockNvidiaBroker::ioctl`] on the
/// exact bytes received by the simulated host driver (used for TOCTOU auditing).
pub type DriverByteAuditHook = std::sync::Arc<dyn Fn(u64, &[u8]) -> bool + Send + Sync>;

/// Deterministic mock device broker & NVIDIA host driver implementing [`BrokerTransport`].
pub struct MockNvidiaBroker {
    arena_base: u64,
    arena_capacity: usize,
    host_gpus: Vec<HostGpuConfig>,
    host_mig_slices: Vec<(u32, MigSliceAssignment)>,
    next_fd: AtomicU32,
    next_map_id: AtomicU64,
    pub(super) open_fds: RwLock<BTreeMap<BrokerFdId, String>>,
    transient_maps: RwLock<BTreeMap<TransientMapId, (ExtentRun, Prot)>>,
    poll_latches: Mutex<BTreeMap<BrokerFdId, u32>>,
    poll_notify: Option<Arc<MockPollNotify>>,
    poll_notifier_taken: AtomicBool,
    ioctl_log: Mutex<Vec<RecordedBrokerIoctl>>,
    record_log: AtomicBool,
    audit_hook: RwLock<Option<DriverByteAuditHook>>,
    audit_violations: AtomicU64,
    ioctl_delay: RwLock<Option<Duration>>,
    last_uvm_init_flags: AtomicU64,
    checkpoint_helper_calls: AtomicU64,
}

impl MockNvidiaBroker {
    /// Create a mock broker simulating a host machine with `host_gpus`.
    pub fn new(host_gpus: Vec<HostGpuConfig>) -> Self {
        let mut host_mig_slices = Vec::new();
        for g in &host_gpus {
            if let Some(m) = &g.mig_slice {
                host_mig_slices.push((g.host_gpu_id, m.clone()));
            }
        }
        Self {
            arena_base: 0x0000_7F00_0000_0000,
            arena_capacity: 4 * 1024 * 1024, // 4 MiB arena
            host_gpus,
            host_mig_slices,
            next_fd: AtomicU32::new(10),
            next_map_id: AtomicU64::new(1),
            open_fds: RwLock::new(BTreeMap::new()),
            transient_maps: RwLock::new(BTreeMap::new()),
            poll_latches: Mutex::new(BTreeMap::new()),
            poll_notify: Some(Arc::default()),
            poll_notifier_taken: AtomicBool::new(false),
            ioctl_log: Mutex::new(Vec::new()),
            record_log: AtomicBool::new(true),
            audit_hook: RwLock::new(None),
            audit_violations: AtomicU64::new(0),
            ioctl_delay: RwLock::new(None),
            last_uvm_init_flags: AtomicU64::new(0),
            checkpoint_helper_calls: AtomicU64::new(0),
        }
    }

    /// Disable poll-readiness notifications on this mock transport.
    #[must_use]
    pub fn without_poll_notifier(mut self) -> Self {
        self.poll_notify = None;
        self
    }

    /// Add additional MIG slices visible to the host driver (e.g. belonging to another tenant).
    pub fn add_host_mig_slice(&mut self, host_gpu_id: u32, slice: MigSliceAssignment) {
        self.host_mig_slices.push((host_gpu_id, slice));
    }

    /// Enable or disable full ioctl log recording (disable during high-volume stress loops).
    pub fn set_record_log(&self, enabled: bool) {
        self.record_log.store(enabled, Ordering::Release);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn insert_open_fd(&self, fd: BrokerFdId, path: impl Into<String>) {
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, path.into());
    }

    /// Install a driver-side byte audit hook; any `false` return increments `audit_violations()`.
    pub fn set_audit_hook(&self, hook: DriverByteAuditHook) {
        *self.audit_hook.write().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Configure an artificial delay inside `ioctl()` (e.g. to simulate blocking driver calls).
    pub fn set_ioctl_delay(&self, delay: Option<Duration>) {
        *self.ioctl_delay.write().unwrap_or_else(|e| e.into_inner()) = delay;
    }

    /// Number of driver-side byte audit violations observed.
    pub fn audit_violations(&self) -> u64 {
        self.audit_violations.load(Ordering::Acquire)
    }

    /// Last flags value received by the host driver on `UVM_INITIALIZE`.
    pub fn last_uvm_init_flags(&self) -> u64 {
        self.last_uvm_init_flags.load(Ordering::Acquire)
    }

    /// Number of checkpoint helper control calls processed by the host driver.
    pub fn checkpoint_helper_calls(&self) -> u64 {
        self.checkpoint_helper_calls.load(Ordering::Acquire)
    }

    /// Snapshot of all recorded ioctls received by the host driver.
    pub fn recorded_ioctls(&self) -> Vec<RecordedBrokerIoctl> {
        self.ioctl_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Number of currently open broker FDs.
    pub fn open_fd_count(&self) -> usize {
        self.open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Number of currently active transient mirror mappings.
    pub fn active_transient_map_count(&self) -> usize {
        self.transient_maps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Inject a simulated edge-triggered poll event onto `fd`, then notify like the broker.
    pub fn inject_poll_event(&self, fd: BrokerFdId, events: u32) {
        *self
            .poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(fd)
            .or_insert(0) |= events;
        if let Some(notify) = &self.poll_notify {
            notify.update(|(seq, _)| *seq += 1);
        }
    }
}

impl Drop for MockNvidiaBroker {
    fn drop(&mut self) {
        if let Some(notify) = &self.poll_notify {
            notify.update(|(_, closed)| *closed = true);
        }
    }
}

impl BrokerTransport for MockNvidiaBroker {
    fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let fd = BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed));
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, path.to_owned());
        Ok(fd)
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fd)
            .ok_or(PassthroughError::UnknownBrokerFd(fd))?;
        self.poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fd);
        Ok(())
    }

    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let is_uvm_fd = {
            let fds = self.open_fds.read().unwrap_or_else(|e| e.into_inner());
            let Some(path) = fds.get(&fd) else {
                return Err(PassthroughError::UnknownBrokerFd(fd));
            };
            path == "/dev/nvidia-uvm"
        };

        if let Some(delay) = *self.ioctl_delay.read().unwrap_or_else(|e| e.into_inner()) {
            std::thread::sleep(delay);
        }

        if let Some(hook) = self
            .audit_hook
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && !hook(request, param_buf)
        {
            self.audit_violations.fetch_add(1, Ordering::AcqRel);
        }

        if self.record_log.load(Ordering::Acquire) {
            self.ioctl_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedBrokerIoctl {
                    broker_fd: fd,
                    request,
                    arena_offset,
                    input_bytes: param_buf.to_vec(),
                });
        }

        let dispatch_req = if is_uvm_fd {
            request
        } else {
            extract_frontend_nr(request).map_or(request, u64::from)
        };

        match dispatch_req {
            NV_ESC_CARD_INFO => {
                // Host driver returns ALL host GPUs (proxy MUST filter unassigned ones!).
                param_buf.fill(0);
                for (i, g) in self.host_gpus.iter().take(NV_MAX_DEVICES).enumerate() {
                    let entry = NvCardInfoEntry {
                        valid: 1,
                        pci_domain: g.pci_domain,
                        pci_bus: g.pci_bus,
                        pci_slot: g.pci_slot,
                        pci_function: g.pci_function,
                        pci_vendor_id: g.pci_vendor_id,
                        pci_device_id: g.pci_device_id,
                        gpu_id: g.host_gpu_id,
                        minor_number: g.host_minor,
                        flags: 0,
                    };
                    let off = i * NvCardInfoEntry::WIRE_LEN;
                    entry.encode(&mut param_buf[off..off + NvCardInfoEntry::WIRE_LEN]);
                }
                Ok(0)
            }
            NV_ESC_RM_ALLOC => {
                let mut params = NvRmAllocParams::decode(param_buf)?;
                params.status = 0;
                param_buf[..NvRmAllocParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            NV_ESC_RM_FREE => {
                let mut params = NvRmFreeParams::decode(param_buf)?;
                params.status = 0;
                param_buf[..NvRmFreeParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            NV_ESC_RM_CONTROL => {
                let mut hdr = NvRmControlHeader::decode(param_buf)?;
                let payload_len = hdr.params_size as usize;
                let payload_end = NvRmControlHeader::WIRE_LEN
                    .checked_add(payload_len)
                    .filter(|&end| end <= param_buf.len())
                    .ok_or_else(|| {
                        PassthroughError::ValidationFailed(
                            "mock driver: NV_ESC_RM_CONTROL params_size exceeds parameter block"
                                .into(),
                        )
                    })?;
                let payload = &mut param_buf[NvRmControlHeader::WIRE_LEN..payload_end];
                match hdr.cmd {
                    NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS => {
                        if payload.len() < NV_MAX_DEVICES * 4 {
                            return Err(PassthroughError::ValidationFailed(
                                "mock driver: GPU_GET_ATTACHED_IDS payload too short".into(),
                            ));
                        }
                        for i in 0..NV_MAX_DEVICES {
                            payload[i * 4..i * 4 + 4]
                                .copy_from_slice(&NV0000_CTRL_GPU_INVALID_ID.to_le_bytes());
                        }
                        for (i, g) in self.host_gpus.iter().take(NV_MAX_DEVICES).enumerate() {
                            payload[i * 4..i * 4 + 4].copy_from_slice(&g.host_gpu_id.to_le_bytes());
                        }
                        hdr.status = 0;
                    }
                    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => {
                        let mut info = Nv0000GpuIdInfoV2::decode(payload)?;
                        if let Some(g) =
                            self.host_gpus.iter().find(|g| g.host_gpu_id == info.gpu_id)
                        {
                            info.device_instance = g.host_minor;
                            info.sub_device_instance = 0;
                            info.pci_domain = g.pci_domain;
                            info.pci_bus = g.pci_bus;
                            info.pci_slot = g.pci_slot;
                            info.pci_function = g.pci_function;
                            info.pci_vendor_id = g.pci_vendor_id;
                            info.pci_device_id = g.pci_device_id;
                            info.mig_enabled = u8::from(g.mig_slice.is_some());
                            info.encode(payload);
                            hdr.status = 0;
                        } else {
                            hdr.status = 1;
                        }
                    }
                    NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID
                    | crate::abi::constants::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                        let mut q = Nv0000GpuUuidParams::decode(payload)?;
                        if let Some(g) = self.host_gpus.iter().find(|g| g.host_gpu_id == q.gpu_id) {
                            q.uuid = g.uuid;
                            q.encode(payload);
                            hdr.status = 0;
                        } else {
                            hdr.status = 1;
                        }
                    }
                    NV2080_CTRL_CMD_GPU_GET_PARTITIONS
                    | crate::abi::constants::NV2080_CTRL_CMD_GPU_GET_PARTITIONS => {
                        if payload.len() < NvMigPartitionEntry::TOTAL_WIRE_LEN {
                            return Err(PassthroughError::ValidationFailed(
                                "mock driver: GPU_GET_PARTITIONS payload too short".into(),
                            ));
                        }
                        // Host driver returns ALL host MIG slices across all tenants;
                        // the proxy must filter strictly to this sandbox's slice!
                        payload.fill(0);
                        let count = self
                            .host_mig_slices
                            .len()
                            .min(NvMigPartitionEntry::MAX_ENTRIES);
                        payload[0..4].copy_from_slice(&(count as u32).to_le_bytes());
                        for (idx, (_, slice)) in self.host_mig_slices.iter().take(count).enumerate()
                        {
                            let entry = NvMigPartitionEntry {
                                valid: 1,
                                gi_id: slice.gi_id,
                                ci_id: slice.ci_id,
                                uuid: slice.mig_uuid,
                            };
                            let off = 4 + idx * NvMigPartitionEntry::WIRE_LEN;
                            entry.encode(&mut payload[off..off + NvMigPartitionEntry::WIRE_LEN]);
                        }
                        hdr.status = 0;
                    }
                    NV_CTRL_CMD_CHECKPOINT_LOCK
                    | NV_CTRL_CMD_CHECKPOINT_SAVE
                    | NV_CTRL_CMD_CHECKPOINT_RESTORE
                    | NV_CTRL_CMD_CHECKPOINT_UNLOCK => {
                        self.checkpoint_helper_calls.fetch_add(1, Ordering::AcqRel);
                        hdr.status = 0;
                    }
                    _ => {
                        hdr.status = 0;
                    }
                }
                hdr.encode(&mut param_buf[..NvRmControlHeader::WIRE_LEN]);
                Ok(0)
            }
            UVM_INITIALIZE => {
                let mut params = UvmInitializeParams::decode(param_buf)?;
                self.last_uvm_init_flags
                    .store(params.flags, Ordering::Release);
                params.rm_status = 0;
                param_buf[..UvmInitializeParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            UVM_ALLOC_MANAGED | UVM_FREE_MANAGED => {
                let mut params = UvmManagedAllocParams::decode(param_buf)?;
                params.rm_status = 0;
                param_buf[..UvmManagedAllocParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            _ => Ok(0),
        }
    }

    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        let fd = BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed));
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, format!("imported:{external_fd}"));
        Ok(fd)
    }

    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        Ok(10_000 + fd.0)
    }

    #[cfg(all(test, unix))]
    fn export_device_fd(&self, fd: BrokerFdId) -> Result<std::os::fd::OwnedFd, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        std::os::unix::net::UnixStream::pair()
            .map(|(a, _)| a.into())
            .map_err(|e| PassthroughError::BrokerErrno {
                op: "export_device_fd",
                errno: e.raw_os_error().unwrap_or(5),
            })
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        let id = TransientMapId(self.next_map_id.fetch_add(1, Ordering::Relaxed));
        self.transient_maps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (extent, prot));
        Ok(TransientMapping {
            id,
            broker_va: 0x0000_7F80_0000_0000u64.wrapping_add(id.0 * 0x0010_0000),
            len: extent.len,
        })
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.transient_maps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
            .ok_or_else(|| {
                PassthroughError::InvalidArgument(format!("unknown transient map {}", id.0))
            })?;
        Ok(())
    }

    fn arm_poll(&self, fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        self.poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(fd)
            .or_insert(0);
        Ok(())
    }

    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        let Some(shared) = self.poll_notify.clone() else {
            return Ok(None);
        };
        if self.poll_notifier_taken.swap(true, Ordering::AcqRel) {
            return Err(PassthroughError::InvalidArgument(
                "poll notifier already taken".into(),
            ));
        }
        let seen = shared.state.lock().unwrap_or_else(|e| e.into_inner()).0;
        Ok(Some(Box::new(MockPollNotifier { shared, seen })))
    }

    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        let mut latches = self.poll_latches.lock().unwrap_or_else(|e| e.into_inner());
        let val = latches.get(&fd).copied().unwrap_or(0);
        latches.insert(fd, 0);
        Ok(val)
    }

    fn arena_base(&self) -> u64 {
        self.arena_base
    }

    fn arena_capacity(&self) -> usize {
        self.arena_capacity
    }
}
