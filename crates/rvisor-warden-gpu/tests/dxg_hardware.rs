#![forbid(unsafe_code)]

//! Unit, mock, and live RTX 5090 `/dev/dxg` hardware tests covering:
//! - Exact WSL2 `d3dkmthk.h` ABI layouts, offsets, and safe codecs
//! - `NvidiaProxy` wired to Clang-generated `DriverAbi` version tables (`550`..`620`)
//! - `GpuioBrokerTransport` over a real `rvisor-warden-gpuio` child broker process
//! - Mock `/dev/dxg` LUID isolation, leaked-handle closing, handle forgery denial,
//!   nested pointer relocation, zero broker-VA leakage, > 1 MiB cap, and `EOPNOTSUPP`
//!   rejection of `current->mm`-binding compute ioctls
//! - Live RTX 5090 `/dev/dxg` hardware tests (enumeration + multi-adapter LUID
//!   isolation, concurrent TOCTOU mutator assault, zero-downtime `AttachStandby` ->
//!   `CommitActive` -> `Detach` warden upgrade preserving live adapter handles, and
//!   fail-closed `EOPNOTSUPP` rejection). Live hardware tests gracefully skip when
//!   `/dev/dxg` is absent so CI on non-WSL2 hosts stays green.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader};
use std::mem::{align_of, offset_of, size_of};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::{AbiError, ClassId, DriverVersion, constants as nv_abi_const};
#[cfg(target_os = "linux")]
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{
    D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE, D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS,
    D3DKMT_ADAPTERS_MAX, D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY,
    D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY, D3DKMT_ESCAPE_DRIVERPRIVATE,
    D3DKMT_ESCAPE_DRT_TEST, D3dkmtAdapterInfo, D3dkmtAdapterType, D3dkmtCloseAdapter,
    D3dkmtCreateDevice, D3dkmtDestroyDevice, D3dkmtEnumAdapters3, D3dkmtEscape, D3dkmtHandle,
    D3dkmtIsFeatureEnabled, D3dkmtOpenAdapterFromLuid, D3dkmtQueryAdapterInfo,
    D3dkmtQueryVideoMemoryInfo, DXG_DEVICE_PATH, DXGK_FEATURE_HWSCH, DxgError, DxgProxy,
    DxgUpgradeState, KMTQAITYPE_ADAPTERTYPE, KMTQAITYPE_DRIVERVERSION, LX_CREATENATIVEFENCE,
    LX_DXCLOSEADAPTER, LX_DXCREATEALLOCATION, LX_DXCREATECONTEXTVIRTUAL, LX_DXCREATEDEVICE,
    LX_DXCREATEHWQUEUE, LX_DXCREATEPAGINGQUEUE, LX_DXCREATESYNCHRONIZATIONOBJECT,
    LX_DXDESTROYDEVICE, LX_DXENUMADAPTERS3, LX_DXESCAPE, LX_DXLOCK2, LX_DXOPENADAPTERFROMLUID,
    LX_DXQUERYADAPTERINFO, LX_DXQUERYVIDEOMEMORYINFO, LX_DXSUBMITCOMMANDTOHWQUEUE,
    LX_ISFEATUREENABLED, MAX_DXG_NESTED_BYTES, WinLuid,
};
#[cfg(target_os = "linux")]
use rvisor_warden_gpu::dxg::{D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL, probe_host_adapters};
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, IoctlCaller, MockNvidiaBroker, NV_ESC_CARD_INFO, NV_ESC_RM_ALLOC,
    NV_ESC_RM_CONTROL, NV_MAX_DEVICES, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, NV0000_CTRL_GPU_INVALID_ID, NV01_DEVICE_0,
    NV01_ROOT_CLIENT, Nv0000GpuIdInfoV2, NvCardInfoEntry, NvRmAllocParams, NvRmControlHeader,
    NvidiaProxy, VIRTUAL_GPU_ID_BASE,
};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerTransport, CapabilityMask, GuestMemory, PassthroughError,
    TransientMapId, TransientMapping,
};
#[cfg(target_os = "linux")]
use rvisor_warden_gpuio::WardenRole;

#[cfg(target_os = "linux")]
static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);
#[cfg(target_os = "linux")]
static ARENA_SLOT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Allocates a unique page-aligned fixed arena base VA per test so parallel tests
/// in the same process never collide on `MAP_FIXED_NOREPLACE`.
#[cfg(target_os = "linux")]
fn next_test_arena_base() -> u64 {
    let slot = ARENA_SLOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    0x0000_3600_0000_0000 + slot * 0x1000_0000 // 256 MiB stride
}

/// Fresh unique temporary directory cleaned up automatically on drop.
#[cfg(target_os = "linux")]
struct TempDir {
    path: PathBuf,
}

#[cfg(target_os = "linux")]
impl TempDir {
    fn new(label: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-gpu-dxg-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique test temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

#[cfg(target_os = "linux")]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Subprocess entrypoint executing the real `rvisor-warden-gpuio` broker CLI
/// inside a separate OS process (distinct PID/TGID and address space).
#[cfg(target_os = "linux")]
#[test]
fn subproc_gpuio_broker_helper() {
    let Ok(socket) = std::env::var("RVISOR_DXG_TEST_BROKER_SOCKET") else {
        return;
    };
    let arena_base = std::env::var("RVISOR_DXG_TEST_BROKER_ARENA_BASE").unwrap();
    let arena_size = std::env::var("RVISOR_DXG_TEST_BROKER_ARENA_SIZE").unwrap();
    let workers = std::env::var("RVISOR_DXG_TEST_BROKER_WORKERS").unwrap();
    let allow_prefix = std::env::var("RVISOR_DXG_TEST_BROKER_ALLOW_PREFIX").unwrap();

    let args = [
        "--socket",
        socket.as_str(),
        "--arena-base",
        arena_base.as_str(),
        "--arena-size",
        arena_size.as_str(),
        "--workers",
        workers.as_str(),
        "--allow-prefix",
        allow_prefix.as_str(),
    ];
    let code = rvisor_warden_gpuio::run_broker_cli(args);
    std::process::exit(code);
}

/// RAII guard owning a real `rvisor-warden-gpuio` child process.
#[cfg(target_os = "linux")]
struct BrokerChild {
    child: Option<Child>,
    socket_path: PathBuf,
}

#[cfg(target_os = "linux")]
impl BrokerChild {
    fn spawn(dir: &TempDir, arena_base: u64, arena_size: usize, allow_prefix: &str) -> Self {
        let socket_path = dir.join("gpuio.sock");
        let exe = std::env::current_exe().expect("locate current test executable");

        let child = Command::new(exe)
            .args([
                "--exact",
                "subproc_gpuio_broker_helper",
                "--nocapture",
                "--quiet",
            ])
            .env(
                "RVISOR_DXG_TEST_BROKER_SOCKET",
                socket_path.to_str().unwrap(),
            )
            .env(
                "RVISOR_DXG_TEST_BROKER_ARENA_BASE",
                format!("{arena_base:#x}"),
            )
            .env("RVISOR_DXG_TEST_BROKER_ARENA_SIZE", arena_size.to_string())
            .env("RVISOR_DXG_TEST_BROKER_WORKERS", "4")
            .env("RVISOR_DXG_TEST_BROKER_ALLOW_PREFIX", allow_prefix)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn broker helper subprocess");

        // Wrap in `BrokerChild` immediately so any panic while reading READY reaps the child.
        let mut guard = Self {
            child: Some(child),
            socket_path,
        };

        let stdout = guard
            .child
            .as_mut()
            .expect("broker child tracked")
            .stdout
            .take()
            .expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut saw_ready = false;
        while reader.read_line(&mut line).expect("read child stdout") > 0 {
            if line.starts_with("READY ") {
                saw_ready = true;
                break;
            }
            line.clear();
        }
        assert!(
            saw_ready,
            "broker child exited before emitting READY line (last stdout: `{line}`)"
        );

        guard
    }

    fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn wait_exit_within(&mut self, timeout: Duration) -> ExitStatus {
        let child = self.child.as_mut().expect("broker child still tracked");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait broker child") {
                self.child = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "broker child did not exit within {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for BrokerChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Mock `/dev/dxg` Broker (runs everywhere, including CI)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct MockHostAdapter {
    luid: WinLuid,
    adapter_type: D3dkmtAdapterType,
    driver_version: u32,
    vram_budget: u64,
    hwsch_enabled: bool,
}

struct MockDxgBroker {
    arena_base: u64,
    arena_capacity: usize,
    host_adapters: Vec<MockHostAdapter>,
    next_fd: AtomicU32,
    next_handle: AtomicU32,
    open_fds: RwLock<BTreeSet<BrokerFdId>>,
    /// Live host adapter handles currently open in the mock kernel.
    live_host_adapters: Mutex<BTreeMap<D3dkmtHandle, WinLuid>>,
    /// Live host device handles currently open in the mock kernel.
    live_host_devices: Mutex<BTreeMap<D3dkmtHandle, D3dkmtHandle>>,
    /// All closed host adapter handles (to verify filtered handles are closed!).
    closed_host_adapters: Mutex<Vec<D3dkmtHandle>>,
    /// Observed nested pointers passed into `ioctl` (must lie inside broker arena!).
    observed_nested_ptrs: Mutex<Vec<(u64, u64)>>,
    /// Optional forced negative return code for testing error copy-out suppression.
    force_negative_ret: Mutex<Option<i32>>,
    ioctl_count: AtomicU64,
}

impl MockDxgBroker {
    fn new(host_adapters: Vec<MockHostAdapter>) -> Self {
        Self {
            arena_base: 0x0000_7E00_0000_0000,
            arena_capacity: 4 * 1024 * 1024,
            host_adapters,
            next_fd: AtomicU32::new(7),
            next_handle: AtomicU32::new(0x4000_0000),
            open_fds: RwLock::new(BTreeSet::new()),
            live_host_adapters: Mutex::new(BTreeMap::new()),
            live_host_devices: Mutex::new(BTreeMap::new()),
            closed_host_adapters: Mutex::new(Vec::new()),
            observed_nested_ptrs: Mutex::new(Vec::new()),
            force_negative_ret: Mutex::new(None),
            ioctl_count: AtomicU64::new(0),
        }
    }

    fn alloc_handle(&self) -> D3dkmtHandle {
        D3dkmtHandle::new(self.next_handle.fetch_add(0x40, Ordering::Relaxed))
    }

    fn live_adapter_handles(&self) -> BTreeMap<D3dkmtHandle, WinLuid> {
        self.live_host_adapters.lock().unwrap().clone()
    }

    fn live_device_handles(&self) -> BTreeMap<D3dkmtHandle, D3dkmtHandle> {
        self.live_host_devices.lock().unwrap().clone()
    }

    fn closed_adapter_handles(&self) -> Vec<D3dkmtHandle> {
        self.closed_host_adapters.lock().unwrap().clone()
    }

    fn observed_nested_ptrs(&self) -> Vec<(u64, u64)> {
        self.observed_nested_ptrs.lock().unwrap().clone()
    }

    fn set_force_negative_ret(&self, val: Option<i32>) {
        *self.force_negative_ret.lock().unwrap() = val;
    }

    fn ioctl_count(&self) -> u64 {
        self.ioctl_count.load(Ordering::Acquire)
    }

    fn find_host_adapter(&self, luid: WinLuid) -> Option<&MockHostAdapter> {
        self.host_adapters.iter().find(|a| a.luid == luid)
    }
}

impl BrokerTransport for MockDxgBroker {
    fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        if path != DXG_DEVICE_PATH {
            return Err(PassthroughError::DeviceNotAssigned(path.to_owned()));
        }
        let fd = BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed));
        self.open_fds.write().unwrap().insert(fd);
        Ok(fd)
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        if !self.open_fds.write().unwrap().remove(&fd) {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        self.live_host_adapters.lock().unwrap().clear();
        self.live_host_devices.lock().unwrap().clear();
        Ok(())
    }

    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        if !self.open_fds.read().unwrap().contains(&fd) {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        self.ioctl_count.fetch_add(1, Ordering::AcqRel);

        if let Some(neg) = *self.force_negative_ret.lock().unwrap() {
            // Mutate param_buf with poison bytes to prove proxy skips copy-out on negative ret!
            param_buf.fill(0xEE);
            return Ok(neg);
        }

        let base_va = self.arena_base + arena_offset;

        match request {
            LX_DXENUMADAPTERS3 => {
                let mut req = D3dkmtEnumAdapters3::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                self.observed_nested_ptrs
                    .lock()
                    .unwrap()
                    .push((request, req.adapters));
                if req.adapters == 0 || (req.adapter_count as usize) < self.host_adapters.len() {
                    req.adapter_count = self.host_adapters.len() as u32;
                    param_buf[..D3dkmtEnumAdapters3::WIRE_LEN].copy_from_slice(&req.to_bytes());
                    return Ok(0);
                }
                let nested_rel = req.adapters.checked_sub(base_va).ok_or_else(|| {
                    PassthroughError::ValidationFailed(
                        "LX_DXENUMADAPTERS3 adapters pointer outside broker arena!".into(),
                    )
                })? as usize;
                let mut live = self.live_host_adapters.lock().unwrap();
                for (i, adapter) in self.host_adapters.iter().enumerate() {
                    let handle = self.alloc_handle();
                    live.insert(handle, adapter.luid);
                    let info = D3dkmtAdapterInfo {
                        adapter_handle: handle,
                        adapter_luid: adapter.luid,
                        num_sources: 0,
                        present_move_regions_preferred: 0,
                    };
                    let off = nested_rel + i * D3dkmtAdapterInfo::WIRE_LEN;
                    param_buf[off..off + D3dkmtAdapterInfo::WIRE_LEN]
                        .copy_from_slice(&info.to_bytes());
                }
                req.adapter_count = self.host_adapters.len() as u32;
                param_buf[..D3dkmtEnumAdapters3::WIRE_LEN].copy_from_slice(&req.to_bytes());
                Ok(0)
            }
            LX_DXOPENADAPTERFROMLUID => {
                let mut req = D3dkmtOpenAdapterFromLuid::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                if self.find_host_adapter(req.adapter_luid).is_none() {
                    return Err(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    });
                }
                let h = self.alloc_handle();
                self.live_host_adapters
                    .lock()
                    .unwrap()
                    .insert(h, req.adapter_luid);
                req.adapter_handle = h;
                param_buf[..D3dkmtOpenAdapterFromLuid::WIRE_LEN].copy_from_slice(&req.to_bytes());
                Ok(0)
            }
            LX_DXCLOSEADAPTER => {
                let req = D3dkmtCloseAdapter::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                let removed = self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .remove(&req.adapter_handle);
                if removed.is_none() {
                    return Err(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    });
                }
                self.closed_host_adapters
                    .lock()
                    .unwrap()
                    .push(req.adapter_handle);
                Ok(0)
            }
            LX_DXCREATEDEVICE => {
                let mut req = D3dkmtCreateDevice::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                if !self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .contains_key(&req.adapter)
                {
                    return Err(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    });
                }
                let dev = self.alloc_handle();
                self.live_host_devices
                    .lock()
                    .unwrap()
                    .insert(dev, req.adapter);
                req.device = dev;
                param_buf[..D3dkmtCreateDevice::WIRE_LEN].copy_from_slice(&req.to_bytes());
                Ok(0)
            }
            LX_DXDESTROYDEVICE => {
                let req = D3dkmtDestroyDevice::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                if self
                    .live_host_devices
                    .lock()
                    .unwrap()
                    .remove(&req.device)
                    .is_none()
                {
                    return Err(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    });
                }
                Ok(0)
            }
            LX_DXQUERYADAPTERINFO => {
                let req = D3dkmtQueryAdapterInfo::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                self.observed_nested_ptrs
                    .lock()
                    .unwrap()
                    .push((request, req.private_data));
                let luid = *self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .get(&req.adapter)
                    .ok_or(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    })?;
                let adapter = self.find_host_adapter(luid).unwrap();
                if req.private_data_size > 0 {
                    let nested_rel = req.private_data.checked_sub(base_va).ok_or_else(|| {
                        PassthroughError::ValidationFailed(
                            "LX_DXQUERYADAPTERINFO private_data pointer outside broker arena!"
                                .into(),
                        )
                    })? as usize;
                    let sz = req.private_data_size as usize;
                    let dst = &mut param_buf[nested_rel..nested_rel + sz];
                    match req.info_type {
                        KMTQAITYPE_ADAPTERTYPE if sz >= 4 => {
                            dst[..4].copy_from_slice(&adapter.adapter_type.to_bytes());
                        }
                        KMTQAITYPE_DRIVERVERSION if sz >= 4 => {
                            dst[..4].copy_from_slice(&adapter.driver_version.to_le_bytes());
                        }
                        _ => {
                            for (i, b) in dst.iter_mut().enumerate() {
                                *b = (i as u8) ^ 0x5A;
                            }
                        }
                    }
                }
                Ok(0)
            }
            LX_DXQUERYVIDEOMEMORYINFO => {
                let mut req = D3dkmtQueryVideoMemoryInfo::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                let luid = *self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .get(&req.adapter)
                    .ok_or(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    })?;
                let adapter = self.find_host_adapter(luid).unwrap();
                req.budget = adapter.vram_budget;
                req.current_usage = 128 * 1024 * 1024;
                req.available_for_reservation = adapter.vram_budget / 2;
                param_buf[..D3dkmtQueryVideoMemoryInfo::WIRE_LEN].copy_from_slice(&req.to_bytes());
                Ok(0)
            }
            LX_DXESCAPE => {
                let req = D3dkmtEscape::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                self.observed_nested_ptrs
                    .lock()
                    .unwrap()
                    .push((request, req.priv_drv_data));
                if !self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .contains_key(&req.adapter)
                {
                    return Err(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    });
                }
                if req.priv_drv_data_size > 0 {
                    let nested_rel = req.priv_drv_data.checked_sub(base_va).ok_or_else(|| {
                        PassthroughError::ValidationFailed(
                            "LX_DXESCAPE priv_drv_data pointer outside broker arena!".into(),
                        )
                    })? as usize;
                    let sz = req.priv_drv_data_size as usize;
                    // XOR payload bytes in-place to prove bidirectional nested copy-in/copy-out.
                    for b in &mut param_buf[nested_rel..nested_rel + sz] {
                        *b ^= 0xA5;
                    }
                }
                Ok(0)
            }
            LX_ISFEATUREENABLED => {
                let mut req = D3dkmtIsFeatureEnabled::from_bytes(param_buf)
                    .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))?;
                let luid = *self
                    .live_host_adapters
                    .lock()
                    .unwrap()
                    .get(&req.adapter)
                    .ok_or(PassthroughError::BrokerErrno {
                        op: "ioctl",
                        errno: 22,
                    })?;
                let adapter = self.find_host_adapter(luid).unwrap();
                req.result.version = 1;
                req.result.flags = if adapter.hwsch_enabled {
                    0x000F
                } else {
                    0x0002
                };
                param_buf[..D3dkmtIsFeatureEnabled::WIRE_LEN].copy_from_slice(&req.to_bytes());
                Ok(0)
            }
            _ => Err(PassthroughError::BrokerErrno {
                op: "ioctl",
                errno: 25, // ENOTTY
            }),
        }
    }

    fn import_fd(&self, _external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused in mock".into()))
    }

    fn export_fd(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused in mock".into()))
    }

    fn map_transient(
        &self,
        _extent: ExtentRun,
        _prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused in mock".into()))
    }

    fn unmap_transient(&self, _id: TransientMapId) -> Result<(), PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused in mock".into()))
    }

    fn arm_poll(&self, _fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
        Ok(())
    }

    fn take_poll_latch(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }

    fn arena_base(&self) -> u64 {
        self.arena_base
    }

    fn arena_capacity(&self) -> usize {
        self.arena_capacity
    }
}

fn sample_two_host_adapters() -> Vec<MockHostAdapter> {
    vec![
        MockHostAdapter {
            luid: WinLuid::new(0x1111_0001, 0),
            adapter_type: D3dkmtAdapterType { value: 0x0000_20A1 }, // integrated
            driver_version: 3200,
            vram_budget: 16 * 1024 * 1024 * 1024,
            hwsch_enabled: false,
        },
        MockHostAdapter {
            luid: WinLuid::new(0x2222_0002, 0),
            adapter_type: D3dkmtAdapterType { value: 0x0000_0091 }, // discrete RTX class
            driver_version: 3200,
            vram_budget: 32 * 1024 * 1024 * 1024,
            hwsch_enabled: true,
        },
    ]
}

// ===========================================================================
// 1. Unconditional Unit & Mock Tests (run everywhere, including CI)
// ===========================================================================

#[test]
fn dxg_abi_struct_layouts_and_codecs_match_wsl2_headers() {
    // Exact ioctl codes verified against `include/misc/d3dkmthk.h` (WSL2 Linux 6.18.58).
    assert_eq!(LX_DXOPENADAPTERFROMLUID, 0xc00c_4701);
    assert_eq!(LX_DXCREATEDEVICE, 0xc040_4702);
    assert_eq!(LX_DXQUERYADAPTERINFO, 0xc018_4709);
    assert_eq!(LX_DXQUERYVIDEOMEMORYINFO, 0xc038_470a);
    assert_eq!(LX_DXESCAPE, 0xc020_470d);
    assert_eq!(LX_DXCLOSEADAPTER, 0xc004_4715);
    assert_eq!(LX_DXDESTROYDEVICE, 0xc004_4719);
    assert_eq!(LX_DXENUMADAPTERS3, 0xc018_473e);
    assert_eq!(LX_ISFEATUREENABLED, 0xc00c_4749);

    assert_eq!(size_of::<D3dkmtOpenAdapterFromLuid>(), 12);
    assert_eq!(align_of::<D3dkmtOpenAdapterFromLuid>(), 4);
    assert_eq!(offset_of!(D3dkmtOpenAdapterFromLuid, adapter_handle), 8);

    assert_eq!(size_of::<D3dkmtCreateDevice>(), 64);
    assert_eq!(align_of::<D3dkmtCreateDevice>(), 8);
    assert_eq!(offset_of!(D3dkmtCreateDevice, device), 12);
    assert_eq!(offset_of!(D3dkmtCreateDevice, command_buffer), 16);

    assert_eq!(size_of::<D3dkmtQueryAdapterInfo>(), 24);
    assert_eq!(align_of::<D3dkmtQueryAdapterInfo>(), 8);
    assert_eq!(offset_of!(D3dkmtQueryAdapterInfo, private_data), 8);
    assert_eq!(offset_of!(D3dkmtQueryAdapterInfo, private_data_size), 16);

    assert_eq!(size_of::<D3dkmtQueryVideoMemoryInfo>(), 56);
    assert_eq!(align_of::<D3dkmtQueryVideoMemoryInfo>(), 8);
    assert_eq!(offset_of!(D3dkmtQueryVideoMemoryInfo, budget), 16);
    assert_eq!(
        offset_of!(D3dkmtQueryVideoMemoryInfo, physical_adapter_index),
        48
    );

    assert_eq!(size_of::<D3dkmtEscape>(), 32);
    assert_eq!(align_of::<D3dkmtEscape>(), 8);
    assert_eq!(offset_of!(D3dkmtEscape, priv_drv_data), 16);
    assert_eq!(offset_of!(D3dkmtEscape, priv_drv_data_size), 24);
    assert_eq!(offset_of!(D3dkmtEscape, context), 28);

    assert_eq!(size_of::<D3dkmtEnumAdapters3>(), 24);
    assert_eq!(align_of::<D3dkmtEnumAdapters3>(), 8);
    assert_eq!(offset_of!(D3dkmtEnumAdapters3, adapter_count), 8);
    assert_eq!(offset_of!(D3dkmtEnumAdapters3, adapters), 16);

    assert_eq!(size_of::<D3dkmtAdapterInfo>(), 20);
    assert_eq!(align_of::<D3dkmtAdapterInfo>(), 4);
    assert_eq!(offset_of!(D3dkmtAdapterInfo, adapter_luid), 4);

    assert_eq!(size_of::<D3dkmtIsFeatureEnabled>(), 12);
    assert_eq!(align_of::<D3dkmtIsFeatureEnabled>(), 4);
    assert_eq!(offset_of!(D3dkmtIsFeatureEnabled, result), 8);

    // Safe codec round-trips must zero trailing padding bytes.
    let qai = D3dkmtQueryAdapterInfo {
        adapter: D3dkmtHandle::new(0x4000_0040),
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x0000_0000_0010_2000,
        private_data_size: 4,
        _pad: 0xDEAD_BEEF,
    };
    let enc = qai.to_bytes();
    assert_eq!(&enc[20..24], &[0, 0, 0, 0]);
    let dec = D3dkmtQueryAdapterInfo::from_bytes(&enc).unwrap();
    assert_eq!(dec.adapter, qai.adapter);
    assert_eq!(dec.private_data, qai.private_data);
    assert_eq!(dec._pad, 0);
}

#[test]
fn mock_dxg_luid_isolation_closes_filtered_handles_and_denies_unauthorized_luid() {
    let host_adapters = sample_two_host_adapters();
    let unassigned_luid = host_adapters[0].luid;
    let assigned_luid = host_adapters[1].luid;

    let broker = MockDxgBroker::new(host_adapters);
    let proxy = DxgProxy::new(broker, vec![assigned_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x10_0000, 16 * 1024);

    // 1. Count-only query (`adapters == 0`) must report ONLY `adapter_count == 1`
    //    and close EVERY temporary host adapter handle opened during enumeration!
    let count_req = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 0,
        reserved: 0,
        adapters: 0,
    };
    mem.write_bytes(0x10_0000, &count_req.to_bytes()).unwrap();
    proxy.ioctl(LX_DXENUMADAPTERS3, 0x10_0000, &mem).unwrap();
    let mut out_raw = [0u8; D3dkmtEnumAdapters3::WIRE_LEN];
    mem.read_bytes(0x10_0000, &mut out_raw).unwrap();
    let out = D3dkmtEnumAdapters3::from_bytes(&out_raw).unwrap();
    assert_eq!(out.adapter_count, 1);
    assert_eq!(out.adapters, 0);
    assert!(
        proxy.broker().live_adapter_handles().is_empty(),
        "count-only EnumAdapters3 must not leak any host adapter handles"
    );
    assert_eq!(proxy.broker().closed_adapter_handles().len(), 2);

    // 2. Full EnumAdapters3 with guest buffer: returns ONLY assigned LUID, closes
    //    unassigned host adapter handle automatically, restores guest `adapters` ptr!
    let guest_adapters_ptr = 0x10_1000u64;
    let enum_req = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 4,
        reserved: 0,
        adapters: guest_adapters_ptr,
    };
    mem.write_bytes(0x10_0000, &enum_req.to_bytes()).unwrap();
    proxy.ioctl(LX_DXENUMADAPTERS3, 0x10_0000, &mem).unwrap();

    mem.read_bytes(0x10_0000, &mut out_raw).unwrap();
    let enum_out = D3dkmtEnumAdapters3::from_bytes(&out_raw).unwrap();
    assert_eq!(enum_out.adapter_count, 1);
    assert_eq!(
        enum_out.adapters, guest_adapters_ptr,
        "guest adapters pointer must be restored verbatim (no broker VA leakage)"
    );

    let mut info_raw = [0u8; D3dkmtAdapterInfo::WIRE_LEN];
    mem.read_bytes(guest_adapters_ptr, &mut info_raw).unwrap();
    let info = D3dkmtAdapterInfo::from_bytes(&info_raw).unwrap();
    assert_eq!(info.adapter_luid, assigned_luid);
    assert!(!info.adapter_handle.is_null());

    // Exactly 1 live host adapter handle (assigned) must remain open; unassigned was closed!
    let live = proxy.broker().live_adapter_handles();
    assert_eq!(live.len(), 1);
    assert_eq!(live.get(&info.adapter_handle), Some(&assigned_luid));
    assert_eq!(proxy.tracked_adapter_count(), 1);

    // 3. LX_DXOPENADAPTERFROMLUID on unassigned adapter MUST fail with PermissionDenied
    //    (EACCES) BEFORE touching the broker!
    let before_ioctls = proxy.broker().ioctl_count();
    let denied_open = D3dkmtOpenAdapterFromLuid {
        adapter_luid: unassigned_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x10_2000, &denied_open.to_bytes()).unwrap();
    let err = proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x10_2000, &mem)
        .unwrap_err();
    assert_eq!(
        err,
        DxgError::PermissionDenied {
            luid: unassigned_luid
        }
    );
    assert_eq!(err.errno(), Errno::EACCES.raw());
    assert_eq!(
        proxy.broker().ioctl_count(),
        before_ioctls,
        "denied OpenAdapterFromLuid must never reach broker"
    );
}

#[test]
fn mock_dxg_handle_forgery_nested_pointer_relocation_and_zero_broker_va_leakage() {
    let host_adapters = sample_two_host_adapters();
    let assigned_luid = host_adapters[1].luid;
    let broker = MockDxgBroker::new(host_adapters);
    let arena_base = broker.arena_base();
    let arena_end = arena_base + broker.arena_capacity() as u64;

    let proxy = DxgProxy::new(broker, vec![assigned_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x20_0000, 16 * 1024);

    // Open assigned adapter via OpenAdapterFromLuid.
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: assigned_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x20_0000, &open_req.to_bytes()).unwrap();
    proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x20_0000, &mem)
        .unwrap();
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x20_0000, &mut open_raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;
    assert!(!adapter.is_null());

    // 1. Forged adapter handle MUST be rejected on every adapter-taking ioctl BEFORE touching broker!
    let forged_adapter = D3dkmtHandle::new(0xDEAD_BEEF);
    let ioctls_before = proxy.broker().ioctl_count();

    let qai_forged = D3dkmtQueryAdapterInfo {
        adapter: forged_adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x20_1000,
        private_data_size: 4,
        _pad: 0,
    };
    mem.write_bytes(0x20_0100, &qai_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x20_0100, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let qvmi_forged = D3dkmtQueryVideoMemoryInfo {
        adapter: forged_adapter,
        ..Default::default()
    };
    mem.write_bytes(0x20_0200, &qvmi_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXQUERYVIDEOMEMORYINFO, 0x20_0200, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let esc_forged = D3dkmtEscape {
        adapter: forged_adapter,
        priv_drv_data: 0x20_1000,
        priv_drv_data_size: 16,
        ..Default::default()
    };
    mem.write_bytes(0x20_0300, &esc_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXESCAPE, 0x20_0300, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let ife_forged = D3dkmtIsFeatureEnabled {
        adapter: forged_adapter,
        feature_id: DXGK_FEATURE_HWSCH,
        ..Default::default()
    };
    mem.write_bytes(0x20_0400, &ife_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_ISFEATUREENABLED, 0x20_0400, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let cd_forged = D3dkmtCreateDevice {
        adapter: forged_adapter,
        ..Default::default()
    };
    mem.write_bytes(0x20_0500, &cd_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXCREATEDEVICE, 0x20_0500, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let close_forged = D3dkmtCloseAdapter {
        adapter_handle: forged_adapter,
    };
    mem.write_bytes(0x20_0600, &close_forged.to_bytes())
        .unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXCLOSEADAPTER, 0x20_0600, &mem),
        Err(DxgError::UnknownAdapterHandle(forged_adapter))
    );

    let forged_device = D3dkmtHandle::new(0xBAD0_CAFE);
    let dd_forged = D3dkmtDestroyDevice {
        device: forged_device,
    };
    mem.write_bytes(0x20_0700, &dd_forged.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXDESTROYDEVICE, 0x20_0700, &mem),
        Err(DxgError::UnknownDeviceHandle(forged_device))
    );
    assert_eq!(
        proxy.broker().ioctl_count(),
        ioctls_before,
        "forged handles must never reach the broker"
    );

    // 2. Valid nested pointer ioctls (`LX_DXQUERYADAPTERINFO` & `LX_DXESCAPE`):
    //    broker MUST see relocated broker-arena VA, guest MUST see original guest pointer!
    let guest_nested_ptr = 0x20_2000u64;
    let qai_valid = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: guest_nested_ptr,
        private_data_size: 4,
        _pad: 0,
    };
    mem.write_bytes(0x20_0800, &qai_valid.to_bytes()).unwrap();
    proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x20_0800, &mem).unwrap();

    let mut qai_out_raw = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
    mem.read_bytes(0x20_0800, &mut qai_out_raw).unwrap();
    let qai_out = D3dkmtQueryAdapterInfo::from_bytes(&qai_out_raw).unwrap();
    assert_eq!(qai_out.private_data, guest_nested_ptr);

    let mut at_raw = [0u8; 4];
    mem.read_bytes(guest_nested_ptr, &mut at_raw).unwrap();
    let at = D3dkmtAdapterType::from_bytes(&at_raw).unwrap();
    assert!(at.hybrid_discrete());
    assert!(at.render_supported());

    // Create a device and run LX_DXESCAPE with bidirectional nested payload.
    let cd_req = D3dkmtCreateDevice {
        adapter,
        ..Default::default()
    };
    mem.write_bytes(0x20_0900, &cd_req.to_bytes()).unwrap();
    proxy.ioctl(LX_DXCREATEDEVICE, 0x20_0900, &mem).unwrap();
    let mut cd_out_raw = [0u8; D3dkmtCreateDevice::WIRE_LEN];
    mem.read_bytes(0x20_0900, &mut cd_out_raw).unwrap();
    let device = D3dkmtCreateDevice::from_bytes(&cd_out_raw).unwrap().device;
    assert_eq!(proxy.tracked_device_count(), 1);
    assert_eq!(
        proxy.broker().live_device_handles().get(&device),
        Some(&adapter)
    );

    let esc_guest_ptr = 0x20_2400u64;
    let esc_payload = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    mem.write_bytes(esc_guest_ptr, &esc_payload).unwrap();
    let esc_req = D3dkmtEscape {
        adapter,
        device,
        escape_type: 0,
        flags: 0,
        priv_drv_data: esc_guest_ptr,
        priv_drv_data_size: esc_payload.len() as u32,
        context: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x20_0A00, &esc_req.to_bytes()).unwrap();
    proxy.ioctl(LX_DXESCAPE, 0x20_0A00, &mem).unwrap();

    let mut esc_out_raw = [0u8; D3dkmtEscape::WIRE_LEN];
    mem.read_bytes(0x20_0A00, &mut esc_out_raw).unwrap();
    let esc_out = D3dkmtEscape::from_bytes(&esc_out_raw).unwrap();
    assert_eq!(esc_out.priv_drv_data, esc_guest_ptr);
    let mut esc_reply = [0u8; 8];
    mem.read_bytes(esc_guest_ptr, &mut esc_reply).unwrap();
    for i in 0..8 {
        assert_eq!(esc_reply[i], esc_payload[i] ^ 0xA5);
    }

    // Verify broker observed ONLY relocated broker-arena pointers (never guest VAs!).
    let observed = proxy.broker().observed_nested_ptrs();
    assert_eq!(observed.len(), 2);
    for &(req_code, ptr_seen) in &observed {
        assert!(
            (arena_base..arena_end).contains(&ptr_seen),
            "broker saw non-arena pointer 0x{ptr_seen:x} for ioctl 0x{req_code:x}"
        );
    }

    // Scan entire guest memory to verify ZERO bytes encode any broker arena VA!
    let mut all_guest = vec![0u8; mem.len()];
    mem.read_bytes(mem.base_addr(), &mut all_guest).unwrap();
    for chunk in all_guest.windows(8) {
        let val = u64::from_le_bytes(chunk.try_into().unwrap());
        assert!(
            !(arena_base..arena_end).contains(&val),
            "broker arena VA 0x{val:x} leaked into guest memory!"
        );
    }

    // 3. Negative ioctl return MUST skip copy-out (no poison bytes written to guest!).
    proxy.broker().set_force_negative_ret(Some(-5));
    mem.write_bytes(guest_nested_ptr, &[0x12, 0x34, 0x56, 0x78])
        .unwrap();
    mem.write_bytes(0x20_0800, &qai_valid.to_bytes()).unwrap();
    let neg_ret = proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x20_0800, &mem).unwrap();
    assert_eq!(neg_ret, -5);
    let mut after_neg = [0u8; 4];
    mem.read_bytes(guest_nested_ptr, &mut after_neg).unwrap();
    assert_eq!(
        after_neg,
        [0x12, 0x34, 0x56, 0x78],
        "negative ioctl return must NOT copy-out into guest memory"
    );
    proxy.broker().set_force_negative_ret(None);

    // 4. Destroy device and close adapter; verify already-closed handles are rejected!
    let dd = D3dkmtDestroyDevice { device };
    mem.write_bytes(0x20_0B00, &dd.to_bytes()).unwrap();
    proxy.ioctl(LX_DXDESTROYDEVICE, 0x20_0B00, &mem).unwrap();
    assert_eq!(proxy.tracked_device_count(), 0);
    assert!(proxy.broker().live_device_handles().is_empty());
    assert_eq!(
        proxy.ioctl(LX_DXDESTROYDEVICE, 0x20_0B00, &mem),
        Err(DxgError::UnknownDeviceHandle(device))
    );

    let close = D3dkmtCloseAdapter {
        adapter_handle: adapter,
    };
    mem.write_bytes(0x20_0C00, &close.to_bytes()).unwrap();
    proxy.ioctl(LX_DXCLOSEADAPTER, 0x20_0C00, &mem).unwrap();
    assert_eq!(proxy.tracked_adapter_count(), 0);
    assert_eq!(
        proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x20_0800, &mem),
        Err(DxgError::UnknownAdapterHandle(adapter))
    );
}

#[test]
fn mock_dxg_rejects_oversized_nested_buffers_overflow_and_mm_bound_compute_ioctls() {
    let host_adapters = sample_two_host_adapters();
    let assigned_luid = host_adapters[1].luid;
    let proxy = DxgProxy::new(MockDxgBroker::new(host_adapters), vec![assigned_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x30_0000, 16 * 1024);

    // Open assigned adapter first.
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: assigned_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x30_0000, &open_req.to_bytes()).unwrap();
    proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x30_0000, &mem)
        .unwrap();
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x30_0000, &mut open_raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;

    let before = proxy.broker().ioctl_count();

    // 1. > 1 MiB nested buffers rejected BEFORE touching broker!
    let qai_huge = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: 0,
        private_data: 0x30_1000,
        private_data_size: (MAX_DXG_NESTED_BYTES + 1) as u32,
        _pad: 0,
    };
    mem.write_bytes(0x30_0100, &qai_huge.to_bytes()).unwrap();
    assert!(matches!(
        proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x30_0100, &mem),
        Err(DxgError::NestedBufferTooLarge { .. })
    ));

    let esc_huge = D3dkmtEscape {
        adapter,
        priv_drv_data: 0x30_1000,
        priv_drv_data_size: 2 * 1024 * 1024,
        ..Default::default()
    };
    mem.write_bytes(0x30_0200, &esc_huge.to_bytes()).unwrap();
    assert!(matches!(
        proxy.ioctl(LX_DXESCAPE, 0x30_0200, &mem),
        Err(DxgError::NestedBufferTooLarge { .. })
    ));

    // 2. Adapter count cap & integer overflow protection (`u32::MAX * 20`).
    for bad_count in [(D3DKMT_ADAPTERS_MAX + 1) as u32, u32::MAX] {
        let ea_bad = D3dkmtEnumAdapters3 {
            filter: 0,
            adapter_count: bad_count,
            reserved: 0,
            adapters: 0x30_2000,
        };
        mem.write_bytes(0x30_0300, &ea_bad.to_bytes()).unwrap();
        assert!(matches!(
            proxy.ioctl(LX_DXENUMADAPTERS3, 0x30_0300, &mem),
            Err(DxgError::NestedBufferTooLarge { .. } | DxgError::InvalidArgument(_))
        ));
    }

    // 3. Cross-process VRAM query (`process != 0`) and legacy CreateDevice pointers rejected.
    let qvmi_xproc = D3dkmtQueryVideoMemoryInfo {
        process: 12345,
        adapter,
        ..Default::default()
    };
    mem.write_bytes(0x30_0400, &qvmi_xproc.to_bytes()).unwrap();
    assert!(matches!(
        proxy.ioctl(LX_DXQUERYVIDEOMEMORYINFO, 0x30_0400, &mem),
        Err(DxgError::InvalidArgument(_))
    ));

    let cd_legacy_ptr = D3dkmtCreateDevice {
        adapter,
        command_buffer: 0x30_2000,
        command_buffer_size: 4096,
        ..Default::default()
    };
    mem.write_bytes(0x30_0500, &cd_legacy_ptr.to_bytes())
        .unwrap();
    assert!(matches!(
        proxy.ioctl(LX_DXCREATEDEVICE, 0x30_0500, &mem),
        Err(DxgError::InvalidArgument(_))
    ));

    // 4. Every `current->mm`-binding compute/mapping ioctl rejected fail-closed with EOPNOTSUPP!
    for req in [
        LX_DXCREATECONTEXTVIRTUAL,
        LX_DXCREATEALLOCATION,
        LX_DXCREATEPAGINGQUEUE,
        LX_DXCREATESYNCHRONIZATIONOBJECT,
        LX_DXCREATEHWQUEUE,
        LX_DXLOCK2,
        LX_DXSUBMITCOMMANDTOHWQUEUE,
        LX_CREATENATIVEFENCE,
    ] {
        let err = proxy.ioctl(req, 0x30_0000, &mem).unwrap_err();
        assert!(
            matches!(err, DxgError::UnsupportedMmBoundIoctl { request, .. } if request == req),
            "expected UnsupportedMmBoundIoctl for 0x{req:08x}, got {err:?}"
        );
        assert_eq!(err.errno(), Errno::EOPNOTSUPP.raw());
    }

    // Unknown ioctl outside allowlist fails closed.
    assert!(matches!(
        proxy.ioctl(0xc004_9999, 0x30_0000, &mem),
        Err(DxgError::UnsupportedIoctl {
            request: 0xc004_9999
        })
    ));

    // Zero of those rejected requests should have touched the broker!
    assert_eq!(proxy.broker().ioctl_count(), before);
}

#[test]
fn mock_dxg_upgrade_state_handover_validates_invariants() {
    let host_adapters = sample_two_host_adapters();
    let unassigned_luid = host_adapters[0].luid;
    let assigned_luid = host_adapters[1].luid;

    let proxy = DxgProxy::new(MockDxgBroker::new(host_adapters), vec![assigned_luid]);
    let bfd = proxy.open().unwrap();
    let mem = AtomicGuestMemory::new(0x40_0000, 4096);

    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: assigned_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x40_0000, &open_req.to_bytes()).unwrap();
    proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x40_0000, &mem)
        .unwrap();
    let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x40_0000, &mut raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)
        .unwrap()
        .adapter_handle;

    let state = proxy.export_upgrade_state();
    assert_eq!(state.broker_fd, Some(bfd));
    assert_eq!(state.assigned_luids, vec![assigned_luid]);
    assert_eq!(state.adapters, vec![(adapter, assigned_luid, 1)]);

    // Tampered upgrade state with unassigned LUID must be rejected.
    let mut bad_luid_state = state.clone();
    bad_luid_state.adapters = vec![(adapter, unassigned_luid, 1)];
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), bad_luid_state),
        Err(DxgError::PermissionDenied { luid }) if luid == unassigned_luid
    ));

    // Tampered upgrade state with orphan device referencing unknown adapter must be rejected.
    let bad_dev_state = DxgUpgradeState {
        broker_fd: Some(bfd),
        assigned_luids: vec![assigned_luid],
        adapters: vec![],
        devices: vec![(D3dkmtHandle::new(0x5000), adapter)],
    };
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), bad_dev_state),
        Err(DxgError::InvalidArgument(_))
    ));

    // Upgrade state with broker_fd == None but non-empty adapters or devices must be rejected.
    let no_fd_adapters = DxgUpgradeState {
        broker_fd: None,
        assigned_luids: vec![assigned_luid],
        adapters: vec![(adapter, assigned_luid, 1)],
        devices: vec![],
    };
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), no_fd_adapters),
        Err(DxgError::InvalidArgument(_))
    ));
    let no_fd_devices = DxgUpgradeState {
        broker_fd: None,
        assigned_luids: vec![assigned_luid],
        adapters: vec![],
        devices: vec![(D3dkmtHandle::new(0x5000), adapter)],
    };
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), no_fd_devices),
        Err(DxgError::InvalidArgument(_))
    ));

    // Duplicate adapter handles must be rejected.
    let dup_adapters = DxgUpgradeState {
        broker_fd: Some(bfd),
        assigned_luids: vec![assigned_luid],
        adapters: vec![(adapter, assigned_luid, 1), (adapter, assigned_luid, 2)],
        devices: vec![],
    };
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), dup_adapters),
        Err(DxgError::InvalidArgument(_))
    ));

    // Duplicate device handles must be rejected.
    let dev = D3dkmtHandle::new(0x5001);
    let dup_devices = DxgUpgradeState {
        broker_fd: Some(bfd),
        assigned_luids: vec![assigned_luid],
        adapters: vec![(adapter, assigned_luid, 1)],
        devices: vec![(dev, adapter), (dev, adapter)],
    };
    assert!(matches!(
        DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), dup_devices),
        Err(DxgError::InvalidArgument(_))
    ));
}

/// Regression test for Blocking Finding 2:
/// `DxgProxy::handle_escape` MUST reject `driver_known_escape` (`flags = 0x40`),
/// `_D3DKMT_ESCAPE_DRT_TEST` (`escape_type = 8`), other non-DRIVERPRIVATE escape
/// types, and reserved/disallowed flag bits BEFORE touching the broker.
#[test]
fn mock_dxg_escape_rejects_driver_known_escape_drt_test_and_reserved_flags() {
    let host_adapters = sample_two_host_adapters();
    let assigned_luid = host_adapters[1].luid;
    let proxy = DxgProxy::new(MockDxgBroker::new(host_adapters), vec![assigned_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x48_0000, 8192);
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: assigned_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x48_0000, &open_req.to_bytes()).unwrap();
    proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x48_0000, &mem)
        .unwrap();
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x48_0000, &mut open_raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;

    let payload_ptr = 0x48_1000u64;
    mem.write_bytes(payload_ptr, &[0x11, 0x22, 0x33, 0x44])
        .unwrap();

    let before = proxy.broker().ioctl_count();

    // 1. `driver_known_escape` (flags = 0x40 = 1 << 6) MUST be rejected before broker!
    let esc_driver_known = D3dkmtEscape {
        adapter,
        device: D3dkmtHandle::NULL,
        escape_type: D3DKMT_ESCAPE_DRIVERPRIVATE,
        flags: D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE,
        priv_drv_data: payload_ptr,
        priv_drv_data_size: 4,
        context: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x48_0100, &esc_driver_known.to_bytes())
        .unwrap();
    assert!(matches!(
        proxy.ioctl(LX_DXESCAPE, 0x48_0100, &mem),
        Err(DxgError::InvalidArgument(_))
    ));

    // 2. `_D3DKMT_ESCAPE_DRT_TEST` (escape_type = 8) and other non-DRIVERPRIVATE types MUST be rejected!
    for bad_type in [D3DKMT_ESCAPE_DRT_TEST, 1, 4, 5, 6, 7, 1024] {
        let esc_bad_type = D3dkmtEscape {
            adapter,
            device: D3dkmtHandle::NULL,
            escape_type: bad_type,
            flags: 0,
            priv_drv_data: payload_ptr,
            priv_drv_data_size: 4,
            context: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x48_0100, &esc_bad_type.to_bytes())
            .unwrap();
        assert!(
            matches!(
                proxy.ioctl(LX_DXESCAPE, 0x48_0100, &mem),
                Err(DxgError::InvalidArgument(_))
            ),
            "escape_type {bad_type} must be rejected"
        );
    }

    // 3. Reserved / virtual_machine_data / driver_common_escape / upper flag bits MUST be rejected!
    for bad_flags in [
        1 << 4,
        1 << 5,
        1 << 7,
        1 << 8,
        1 << 31,
        D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS | D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE,
    ] {
        let esc_bad_flags = D3dkmtEscape {
            adapter,
            device: D3dkmtHandle::NULL,
            escape_type: D3DKMT_ESCAPE_DRIVERPRIVATE,
            flags: bad_flags,
            priv_drv_data: payload_ptr,
            priv_drv_data_size: 4,
            context: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x48_0100, &esc_bad_flags.to_bytes())
            .unwrap();
        assert!(
            matches!(
                proxy.ioctl(LX_DXESCAPE, 0x48_0100, &mem),
                Err(DxgError::InvalidArgument(_))
            ),
            "escape flags 0x{bad_flags:x} must be rejected"
        );
    }

    assert_eq!(
        proxy.broker().ioctl_count(),
        before,
        "rejected LX_DXESCAPE requests must never touch the broker"
    );

    // 4. Allowlisted `D3DKMT_ESCAPE_DRIVERPRIVATE` with safe flags (`hardware_access`) succeeds!
    let esc_ok = D3dkmtEscape {
        adapter,
        device: D3dkmtHandle::NULL,
        escape_type: D3DKMT_ESCAPE_DRIVERPRIVATE,
        flags: D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS,
        priv_drv_data: payload_ptr,
        priv_drv_data_size: 4,
        context: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x48_0100, &esc_ok.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXESCAPE, 0x48_0100, &mem).unwrap(), 0);
    assert_eq!(proxy.broker().ioctl_count(), before + 1);
}

/// Regression test for Blocking Finding 3:
/// `LX_DXENUMADAPTERS3` returns `Ok(0)` with `adapter_count == needed` when
/// `adapters == 0`, and returns `Ok(-75)` (`-EOVERFLOW`) with
/// `adapter_count == needed`, guest array untouched, and ALL host handles closed
/// when `adapters != 0 && guest_cap < allowed.len()`.
#[test]
fn mock_dxg_enum_adapters3_eoverflow_when_non_null_buffer_too_small() {
    let host_adapters = sample_two_host_adapters();
    let assigned = vec![host_adapters[0].luid, host_adapters[1].luid];
    let proxy = DxgProxy::new(MockDxgBroker::new(host_adapters), assigned);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x49_0000, 8192);
    let req_addr = 0x49_0000u64;
    let buf_addr = 0x49_1000u64;

    // 1. Count-only query (`adapters == 0`) -> Ok(0), adapter_count == 2, all host handles closed.
    let count_only = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 0,
        reserved: 0,
        adapters: 0,
    };
    mem.write_bytes(req_addr, &count_only.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXENUMADAPTERS3, req_addr, &mem).unwrap(), 0);
    let mut raw = [0u8; D3dkmtEnumAdapters3::WIRE_LEN];
    mem.read_bytes(req_addr, &mut raw).unwrap();
    let out = D3dkmtEnumAdapters3::from_bytes(&raw).unwrap();
    assert_eq!(out.adapter_count, 2);
    assert_eq!(out.adapters, 0);
    assert!(proxy.broker().live_adapter_handles().is_empty());
    assert_eq!(proxy.tracked_adapter_count(), 0);

    // 2. Non-null `adapters` with too-small capacity (`guest_cap == 1 < 2` and `0 < 2`)
    //    -> Ok(-EOVERFLOW) (-75), adapter_count == 2, guest array untouched, all handles closed!
    let sentinel = [0xABu8; 2 * D3dkmtAdapterInfo::WIRE_LEN];
    for small_cap in [0u32, 1u32] {
        mem.write_bytes(buf_addr, &sentinel).unwrap();
        let too_small = D3dkmtEnumAdapters3 {
            filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
                | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
            adapter_count: small_cap,
            reserved: 0,
            adapters: buf_addr,
        };
        mem.write_bytes(req_addr, &too_small.to_bytes()).unwrap();
        let rc = proxy.ioctl(LX_DXENUMADAPTERS3, req_addr, &mem).unwrap();
        assert_eq!(
            rc,
            -Errno(75).raw(),
            "expected -EOVERFLOW (-75) for non-null adapters with cap={small_cap}"
        );

        mem.read_bytes(req_addr, &mut raw).unwrap();
        let out = D3dkmtEnumAdapters3::from_bytes(&raw).unwrap();
        assert_eq!(out.adapter_count, 2);
        assert_eq!(out.adapters, buf_addr);

        let mut after_buf = [0u8; 2 * D3dkmtAdapterInfo::WIRE_LEN];
        mem.read_bytes(buf_addr, &mut after_buf).unwrap();
        assert_eq!(
            after_buf, sentinel,
            "guest adapters array must remain untouched on -EOVERFLOW"
        );
        assert!(
            proxy.broker().live_adapter_handles().is_empty(),
            "all opened host handles must be closed on -EOVERFLOW"
        );
        assert_eq!(proxy.tracked_adapter_count(), 0);
    }

    // 3. Sufficient capacity (`guest_cap == 2`) succeeds cleanly with Ok(0) and tracks both handles.
    let ok_req = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 2,
        reserved: 0,
        adapters: buf_addr,
    };
    mem.write_bytes(req_addr, &ok_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXENUMADAPTERS3, req_addr, &mem).unwrap(), 0);
    assert_eq!(proxy.tracked_adapter_count(), 2);
    assert_eq!(proxy.broker().live_adapter_handles().len(), 2);
}

/// Deterministic intercepting broker wrapper used to reproduce exact
/// concurrent close/open/create/destroy interleavings without timing races.
type IoctlInterceptor = Box<
    dyn Fn(&MockDxgBroker, BrokerFdId, u64, u64, &mut [u8]) -> Option<Result<i32, PassthroughError>>
        + Send
        + Sync,
>;

struct InterceptingDxgBroker {
    inner: MockDxgBroker,
    interceptor: RwLock<Option<IoctlInterceptor>>,
}

impl InterceptingDxgBroker {
    fn new(host_adapters: Vec<MockHostAdapter>) -> Self {
        Self {
            inner: MockDxgBroker::new(host_adapters),
            interceptor: RwLock::new(None),
        }
    }

    fn set_interceptor(&self, hook: Option<IoctlInterceptor>) {
        *self.interceptor.write().unwrap() = hook;
    }
}

impl BrokerTransport for InterceptingDxgBroker {
    fn open_device(&self, path: &str, flags: u32) -> Result<BrokerFdId, PassthroughError> {
        self.inner.open_device(path, flags)
    }
    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.inner.close_fd(fd)
    }
    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        // Clone Arc-free via read guard only while running hook? No — avoid
        // holding the RwLock across blocking barriers by moving out? Even
        // simpler: tests install a hook once before spawning threads and only
        // replace it after threads join, so holding the read lock while
        // concurrent readers execute is deadlock-free!
        if let Some(hook) = self.interceptor.read().unwrap().as_ref()
            && let Some(res) = hook(&self.inner, fd, request, arena_offset, param_buf)
        {
            return res;
        }
        self.inner.ioctl(fd, request, arena_offset, param_buf)
    }
    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        self.inner.import_fd(external_fd)
    }
    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.export_fd(fd)
    }
    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        self.inner.map_transient(extent, prot)
    }
    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.inner.unmap_transient(id)
    }
    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError> {
        self.inner.arm_poll(fd, events)
    }
    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.take_poll_latch(fd)
    }
    fn arena_base(&self) -> u64 {
        self.inner.arena_base()
    }
    fn arena_capacity(&self) -> usize {
        self.inner.arena_capacity()
    }
}

/// Regression test for Blocking Finding 4 + Minor Polish #4:
/// - `handle_close_adapter` rollback increments refcount by 1 rather than
///   overwriting with a stale `orig_rc` when concurrent opens/closes happen.
/// - `handle_create_device` checks parent adapter presence before inserting
///   into `table.devices`, best-effort destroying the host device (and
///   incrementing `dispatched_ioctls`) if the parent closed concurrently.
/// - `handle_destroy_device` rollback drops the orphan entry if its parent
///   adapter was concurrently closed so `export_upgrade_state` ->
///   `from_upgrade_state` never fails.
#[test]
fn mock_dxg_concurrent_close_adapter_rollback_and_orphan_device_prevention() {
    use std::sync::Barrier;

    let host_adapters = sample_two_host_adapters();
    let assigned_luid = host_adapters[1].luid;

    // -----------------------------------------------------------------------
    // Case A: `handle_close_adapter` rollback preserves concurrent refcount +1
    //         AND concurrent close to 0 -> rollback to 1 (never stale orig_rc).
    // -----------------------------------------------------------------------
    {
        let broker = InterceptingDxgBroker::new(host_adapters.clone());
        let bfd = broker.open_device(DXG_DEVICE_PATH, 2).unwrap();
        let adapter = D3dkmtHandle::new(0x4000_0040);
        broker
            .inner
            .live_host_adapters
            .lock()
            .unwrap()
            .insert(adapter, assigned_luid);

        // Start with refcount = 2 on `adapter`.
        let proxy = Arc::new(
            DxgProxy::from_upgrade_state(
                broker,
                DxgUpgradeState {
                    broker_fd: Some(bfd),
                    assigned_luids: vec![assigned_luid],
                    adapters: vec![(adapter, assigned_luid, 2)],
                    devices: vec![],
                },
            )
            .unwrap(),
        );
        let mem = Arc::new(AtomicGuestMemory::new(0x4A_0000, 4096));

        // Sub-case A1: Thread 1 closes `adapter` (rc 2 -> 1), pauses in broker;
        // main thread concurrently opens `adapter` (mock returns SAME handle,
        // rc 1 -> 2); Thread 1's close fails (-5) -> rollback MUST produce rc = 3!
        let entered_close = Arc::new(Barrier::new(2));
        let release_close = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&entered_close);
        let b2 = Arc::clone(&release_close);
        let close_calls = Arc::new(AtomicU32::new(0));
        let cc = Arc::clone(&close_calls);
        proxy.broker().set_interceptor(Some(Box::new(
            move |_inner, _fd, req, _off, buf| match req {
                LX_DXCLOSEADAPTER => {
                    if cc.fetch_add(1, Ordering::AcqRel) == 0 {
                        b1.wait();
                        b2.wait();
                        return Some(Ok(-5));
                    }
                    None
                }
                LX_DXOPENADAPTERFROMLUID => {
                    // Return the exact same handle to increment its refcount concurrently.
                    let mut oa = D3dkmtOpenAdapterFromLuid::from_bytes(buf).unwrap();
                    oa.adapter_handle = adapter;
                    buf[..D3dkmtOpenAdapterFromLuid::WIRE_LEN].copy_from_slice(&oa.to_bytes());
                    Some(Ok(0))
                }
                _ => None,
            },
        )));

        let close_req = D3dkmtCloseAdapter {
            adapter_handle: adapter,
        };
        mem.write_bytes(0x4A_0000, &close_req.to_bytes()).unwrap();
        let p_t1 = Arc::clone(&proxy);
        let m_t1 = Arc::clone(&mem);
        let t1 = thread::spawn(move || p_t1.ioctl(LX_DXCLOSEADAPTER, 0x4A_0000, m_t1.as_ref()));

        // Wait until Thread 1 has decremented rc (2 -> 1) and entered broker.
        entered_close.wait();
        let open_req = D3dkmtOpenAdapterFromLuid {
            adapter_luid: assigned_luid,
            adapter_handle: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x4A_0100, &open_req.to_bytes()).unwrap();
        assert_eq!(
            proxy
                .ioctl(LX_DXOPENADAPTERFROMLUID, 0x4A_0100, mem.as_ref())
                .unwrap(),
            0
        );
        // Release Thread 1 so its close fails (-5) and rolls back.
        release_close.wait();
        assert_eq!(t1.join().unwrap().unwrap(), -5);

        let st = proxy.export_upgrade_state();
        assert_eq!(
            st.adapters,
            vec![(adapter, assigned_luid, 3)],
            "close rollback must add +1 (2 + 1 = 3), not overwrite with stale orig_rc=2"
        );

        // Sub-case A2: Now drop refcount from 3 -> 2, then race two closes:
        // Thread 1 decrements 2 -> 1 and fails (-5); main thread decrements 1 -> 0
        // and succeeds; Thread 1's rollback MUST restore refcount = 1 (not stale 2)!
        proxy
            .broker()
            .set_interceptor(Some(Box::new(move |_inner, _fd, req, _off, _buf| {
                if req == LX_DXCLOSEADAPTER {
                    Some(Ok(0))
                } else {
                    None
                }
            })));
        assert_eq!(
            proxy
                .ioctl(LX_DXCLOSEADAPTER, 0x4A_0000, mem.as_ref())
                .unwrap(),
            0
        );
        assert_eq!(
            proxy.export_upgrade_state().adapters,
            vec![(adapter, assigned_luid, 2)]
        );

        let entered2 = Arc::new(Barrier::new(2));
        let release2 = Arc::new(Barrier::new(2));
        let e2 = Arc::clone(&entered2);
        let r2 = Arc::clone(&release2);
        let seq = Arc::new(AtomicU32::new(0));
        let s2 = Arc::clone(&seq);
        proxy
            .broker()
            .set_interceptor(Some(Box::new(move |_inner, _fd, req, _off, _buf| {
                if req == LX_DXCLOSEADAPTER {
                    if s2.fetch_add(1, Ordering::AcqRel) == 0 {
                        e2.wait();
                        r2.wait();
                        return Some(Ok(-5));
                    }
                    return Some(Ok(0));
                }
                None
            })));

        let p_t2 = Arc::clone(&proxy);
        let m_t2 = Arc::clone(&mem);
        let t2 = thread::spawn(move || p_t2.ioctl(LX_DXCLOSEADAPTER, 0x4A_0000, m_t2.as_ref()));
        entered2.wait();
        // Concurrent second close succeeds and removes the adapter (1 -> 0).
        assert_eq!(
            proxy
                .ioctl(LX_DXCLOSEADAPTER, 0x4A_0000, mem.as_ref())
                .unwrap(),
            0
        );
        assert_eq!(proxy.tracked_adapter_count(), 0);
        release2.wait();
        assert_eq!(t2.join().unwrap().unwrap(), -5);

        assert_eq!(
            proxy.export_upgrade_state().adapters,
            vec![(adapter, assigned_luid, 1)],
            "close rollback after concurrent final close must restore refcount=1, not stale orig_rc=2"
        );
    }

    // -----------------------------------------------------------------------
    // Case B: `handle_create_device` concurrent with `handle_close_adapter`
    //         MUST NOT insert an orphan device, MUST best-effort destroy the
    //         newly created host device, and MUST increment `dispatched_ioctls`.
    // -----------------------------------------------------------------------
    {
        let broker = InterceptingDxgBroker::new(host_adapters.clone());
        let proxy = Arc::new(DxgProxy::new(broker, vec![assigned_luid]));
        proxy.open().unwrap();
        let mem = Arc::new(AtomicGuestMemory::new(0x4B_0000, 4096));

        let open_req = D3dkmtOpenAdapterFromLuid {
            adapter_luid: assigned_luid,
            adapter_handle: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x4B_0000, &open_req.to_bytes()).unwrap();
        proxy
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x4B_0000, mem.as_ref())
            .unwrap();
        let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
        mem.read_bytes(0x4B_0000, &mut raw).unwrap();
        let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)
            .unwrap()
            .adapter_handle;

        let entered_create = Arc::new(Barrier::new(2));
        let release_create = Arc::new(Barrier::new(2));
        let ec = Arc::clone(&entered_create);
        let rc = Arc::clone(&release_create);
        proxy
            .broker()
            .set_interceptor(Some(Box::new(move |inner, fd, req, off, buf| {
                if req == LX_DXCREATEDEVICE {
                    // Create host device while adapter is still live, then pause
                    // so main thread concurrently closes the parent adapter!
                    let res = inner.ioctl(fd, req, off, buf);
                    ec.wait();
                    rc.wait();
                    return Some(res);
                }
                None
            })));

        let cd_req = D3dkmtCreateDevice {
            adapter,
            ..Default::default()
        };
        mem.write_bytes(0x4B_0100, &cd_req.to_bytes()).unwrap();
        let p_bg = Arc::clone(&proxy);
        let m_bg = Arc::clone(&mem);
        let create_thread =
            thread::spawn(move || p_bg.ioctl(LX_DXCREATEDEVICE, 0x4B_0100, m_bg.as_ref()));

        entered_create.wait();
        // Close parent adapter while `handle_create_device` is returning from broker!
        let close_req = D3dkmtCloseAdapter {
            adapter_handle: adapter,
        };
        mem.write_bytes(0x4B_0200, &close_req.to_bytes()).unwrap();
        assert_eq!(
            proxy
                .ioctl(LX_DXCLOSEADAPTER, 0x4B_0200, mem.as_ref())
                .unwrap(),
            0
        );
        release_create.wait();

        let create_err = create_thread.join().unwrap().unwrap_err();
        assert_eq!(create_err, DxgError::UnknownAdapterHandle(adapter));
        assert_eq!(proxy.tracked_adapter_count(), 0);
        assert_eq!(proxy.tracked_device_count(), 0);
        assert!(
            proxy.broker().inner.live_device_handles().is_empty(),
            "orphan host device must be best-effort destroyed"
        );
        // `dispatched_ioctls` accounts for open + create + close + best-effort destroy == broker count!
        assert_eq!(
            proxy.dispatched_ioctl_count(),
            proxy.broker().inner.ioctl_count()
        );
        // Export -> import succeeds cleanly with zero orphan devices!
        let exported = proxy.export_upgrade_state();
        assert!(
            DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), exported).is_ok(),
            "upgrade state must remain valid with zero orphan devices"
        );
    }

    // -----------------------------------------------------------------------
    // Case C: `handle_destroy_device` rollback when parent adapter concurrently
    //         closed MUST drop the orphan entry so upgrade state stays valid.
    // -----------------------------------------------------------------------
    {
        let broker = InterceptingDxgBroker::new(host_adapters);
        let proxy = Arc::new(DxgProxy::new(broker, vec![assigned_luid]));
        proxy.open().unwrap();
        let mem = Arc::new(AtomicGuestMemory::new(0x4C_0000, 4096));

        let open_req = D3dkmtOpenAdapterFromLuid {
            adapter_luid: assigned_luid,
            adapter_handle: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x4C_0000, &open_req.to_bytes()).unwrap();
        proxy
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x4C_0000, mem.as_ref())
            .unwrap();
        let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
        mem.read_bytes(0x4C_0000, &mut raw).unwrap();
        let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)
            .unwrap()
            .adapter_handle;

        let cd_req = D3dkmtCreateDevice {
            adapter,
            ..Default::default()
        };
        mem.write_bytes(0x4C_0100, &cd_req.to_bytes()).unwrap();
        proxy
            .ioctl(LX_DXCREATEDEVICE, 0x4C_0100, mem.as_ref())
            .unwrap();
        let mut cd_raw = [0u8; D3dkmtCreateDevice::WIRE_LEN];
        mem.read_bytes(0x4C_0100, &mut cd_raw).unwrap();
        let device = D3dkmtCreateDevice::from_bytes(&cd_raw).unwrap().device;
        assert_eq!(proxy.tracked_device_count(), 1);

        let entered_destroy = Arc::new(Barrier::new(2));
        let release_destroy = Arc::new(Barrier::new(2));
        let ed = Arc::clone(&entered_destroy);
        let rd = Arc::clone(&release_destroy);
        proxy
            .broker()
            .set_interceptor(Some(Box::new(move |_inner, _fd, req, _off, _buf| {
                if req == LX_DXDESTROYDEVICE {
                    ed.wait();
                    rd.wait();
                    // Fail destroy so `handle_destroy_device` enters its rollback branch!
                    return Some(Ok(-5));
                }
                None
            })));

        let dd_req = D3dkmtDestroyDevice { device };
        mem.write_bytes(0x4C_0200, &dd_req.to_bytes()).unwrap();
        let p_bg = Arc::clone(&proxy);
        let m_bg = Arc::clone(&mem);
        let destroy_thread =
            thread::spawn(move || p_bg.ioctl(LX_DXDESTROYDEVICE, 0x4C_0200, m_bg.as_ref()));

        entered_destroy.wait();
        // Close parent adapter concurrently while destroy is in flight!
        let close_req = D3dkmtCloseAdapter {
            adapter_handle: adapter,
        };
        mem.write_bytes(0x4C_0300, &close_req.to_bytes()).unwrap();
        assert_eq!(
            proxy
                .ioctl(LX_DXCLOSEADAPTER, 0x4C_0300, mem.as_ref())
                .unwrap(),
            0
        );
        release_destroy.wait();

        assert_eq!(destroy_thread.join().unwrap().unwrap(), -5);
        assert_eq!(proxy.tracked_adapter_count(), 0);
        assert_eq!(
            proxy.tracked_device_count(),
            0,
            "destroy_device rollback must not re-insert orphan device after parent adapter closed"
        );
        let exported = proxy.export_upgrade_state();
        assert!(
            DxgProxy::from_upgrade_state(MockDxgBroker::new(vec![]), exported).is_ok(),
            "upgrade state must remain valid with zero orphan devices"
        );
    }
}

/// Helper building a Linux `_IOWR('F', nr, size)` NVIDIA frontend ioctl code.
const fn nv_iowr(nr: u32, size: u32) -> u64 {
    ((3u64) << 30)
        | (((size as u64) & 0x3FFF) << 16)
        | ((nv_abi_const::NV_IOCTL_MAGIC as u64) << 8)
        | ((nr as u64) & 0xFF)
}

/// Regression test for Blocking Finding 1:
/// - Consistent `extract_frontend_nr` normalization across `NvidiaProxy::ioctl`,
///   `is_state_creating_ioctl`, `check_allowed`, `translate_in`, and `translate_out`
///   for `_IOWR('F', NV_ESC_RM_CONTROL, ...)`, `_IOWR('F', NV_ESC_CARD_INFO, ...)`,
///   and `_IOWR('F', NV_ESC_RM_ALLOC, ...)`.
/// - Fail-closed rejection of untranslated `IoctlKind::Custom` commands
///   (`NV_ESC_IOCTL_XFER_CMD`, `NV_ESC_RM_VID_HEAP_CONTROL`, `NV_ESC_RM_ALLOC_MEMORY`,
///   `NV_ESC_RM_DUP_OBJECT`, `NV_ESC_RM_MAP_MEMORY`, `NV_ESC_REGISTER_FD`,
///   `RmControlHasEmbeddedPtr`, `UVM_MAP_EXTERNAL_ALLOCATION`, and topology-leaking
///   `Simple` RM controls).
/// - `UVM_REGISTER_GPU (0x25)` and `_IOWR('F', NV_ESC_RM_ALLOC, ...)` gated by `SnapshotGate`.
/// - `NV_ESC_RM_ALLOC` oversized payload (> `spec.max_payload` == 48 B) rejected.
/// - Hopper & Blackwell (plus Turing/Ampere/Ada) compute classes classified as
///   `RmObjectKind::ComputeContext` instead of `MiscNonRestorable`.
#[test]
fn nvidia_proxy_driver_abi_security_hardening_regression() {
    let make_gpu = |minor: u32, host_gpu_id: u32, tag: u8| HostGpuConfig {
        host_minor: minor,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: (0x10 + minor) as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2B85,
        model_name: "NVIDIA GeForce RTX 5090".into(),
        driver_version: "620.70.10".into(),
        uuid: GpuUuid([tag; 16]),
        total_vram_bytes: 32 * 1024 * 1024 * 1024,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    };

    // Host has 2 GPUs; sandbox is assigned ONLY host GPU 1 (minor=1, id=0x200).
    let unassigned_gpu = make_gpu(0, 0x0000_0100, 0x11);
    let assigned_gpu = make_gpu(1, 0x0000_0200, 0x22);

    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![unassigned_gpu.clone(), assigned_gpu.clone()]),
            vec![assigned_gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE,
            "620.70.10",
            false,
        )
        .unwrap(),
    );
    let ctl = proxy.open_ctl(0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    let mem = Arc::new(AtomicGuestMemory::new(0x55_0000, 32 * 1024));

    // -----------------------------------------------------------------------
    // 1. `_IOWR('F', NV_ESC_CARD_INFO, ...)` MUST be normalized and filtered! The flat
    //    1024 B table is refused on an ABI-wired proxy and filtered on a legacy one.
    // -----------------------------------------------------------------------
    let card_info_iowr = nv_iowr(nv_abi_const::NV_ESC_CARD_INFO, 1024);
    let card_len = NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN;
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            card_info_iowr,
            0x55_0000,
            card_len,
            mem.as_ref(),
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));
    let legacy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![unassigned_gpu.clone(), assigned_gpu.clone()]),
        vec![assigned_gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let legacy_ctl = legacy.open_ctl(0).unwrap();
    legacy
        .ioctl(
            IoctlCaller::Guest,
            legacy_ctl.guest_fd,
            card_info_iowr,
            0x55_0000,
            card_len,
            mem.as_ref(),
        )
        .unwrap();
    let mut card_raw = vec![0u8; card_len];
    mem.read_bytes(0x55_0000, &mut card_raw).unwrap();
    let mut valid_cards = Vec::new();
    for i in 0..NV_MAX_DEVICES {
        let e = NvCardInfoEntry::decode(
            &card_raw[i * NvCardInfoEntry::WIRE_LEN..(i + 1) * NvCardInfoEntry::WIRE_LEN],
        )
        .unwrap();
        if e.valid != 0 {
            valid_cards.push((i, e));
        }
    }
    assert_eq!(
        valid_cards.len(),
        1,
        "_IOWR('F', NV_ESC_CARD_INFO) must filter out unassigned host GPU 0"
    );
    assert_eq!(valid_cards[0].0, 0);
    assert_eq!(valid_cards[0].1.minor_number, 0);
    assert_eq!(valid_cards[0].1.gpu_id, VIRTUAL_GPU_ID_BASE);

    // -----------------------------------------------------------------------
    // 2. `_IOWR('F', NV_ESC_RM_CONTROL, ...)` MUST run RM control validation
    //    and output filtering (never bypass into `_ => Ok(())`)!
    // -----------------------------------------------------------------------
    // `_IOC_SIZE` must equal the (flat) block length on ABI-wired proxies.
    let rm_ctrl_iowr = |len: usize| nv_iowr(nv_abi_const::NV_ESC_RM_CONTROL, len as u32);

    // 2a. Valid GET_ATTACHED_IDS via `_IOWR('F', NV_ESC_RM_CONTROL, ...)` MUST
    //     filter out unassigned host GPU 0x100 and emit ONLY VIRTUAL_GPU_ID_BASE!
    let mut attached_buf = vec![0u8; NvRmControlHeader::WIRE_LEN + NV_MAX_DEVICES * 4];
    NvRmControlHeader {
        h_client: 0x100,
        h_object: 0x100,
        cmd: NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        flags: 0,
        params_size: (NV_MAX_DEVICES * 4) as u32,
        status: 0,
    }
    .encode(&mut attached_buf[..NvRmControlHeader::WIRE_LEN]);
    mem.write_bytes(0x55_1000, &attached_buf).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            rm_ctrl_iowr(attached_buf.len()),
            0x55_1000,
            attached_buf.len(),
            mem.as_ref(),
        )
        .unwrap();
    let mut attached_out = vec![0u8; attached_buf.len()];
    mem.read_bytes(0x55_1000, &mut attached_out).unwrap();
    let ids = &attached_out[NvRmControlHeader::WIRE_LEN..];
    assert_eq!(
        u32::from_le_bytes(ids[0..4].try_into().unwrap()),
        VIRTUAL_GPU_ID_BASE
    );
    assert_eq!(
        u32::from_le_bytes(ids[4..8].try_into().unwrap()),
        NV0000_CTRL_GPU_INVALID_ID,
        "_IOWR('F', NV_ESC_RM_CONTROL) must filter unassigned host GPUs"
    );

    let before_denied = proxy.passthrough().dispatched_ioctl_count();

    // 2b. Unassigned GPU query via `_IOWR('F', NV_ESC_RM_CONTROL, ...)` MUST fail before broker!
    let mut bad_id_buf = vec![0u8; NvRmControlHeader::WIRE_LEN + Nv0000GpuIdInfoV2::WIRE_LEN];
    NvRmControlHeader {
        h_client: 0x100,
        h_object: 0x100,
        cmd: NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        flags: 0,
        params_size: Nv0000GpuIdInfoV2::WIRE_LEN as u32,
        status: 0,
    }
    .encode(&mut bad_id_buf[..NvRmControlHeader::WIRE_LEN]);
    Nv0000GpuIdInfoV2 {
        gpu_id: unassigned_gpu.host_gpu_id,
        ..Default::default()
    }
    .encode(&mut bad_id_buf[NvRmControlHeader::WIRE_LEN..]);
    mem.write_bytes(0x55_1400, &bad_id_buf).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            rm_ctrl_iowr(bad_id_buf.len()),
            0x55_1400,
            bad_id_buf.len(),
            mem.as_ref(),
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 2c. Unbounded debug control, untranslated Custom RM controls (`RmControlHasEmbeddedPtr`),
    //     and topology-leaking Simple RM controls MUST fail closed BEFORE broker!
    for (cmd, payload_len) in [
        (nv_abi_const::NV83DE_CTRL_CMD_DEBUG_READ_MEMORY, 16usize),
        (nv_abi_const::NV0000_CTRL_CMD_GPU_GET_ID_INFO, 40),
        (nv_abi_const::NV0080_CTRL_CMD_GPU_GET_CLASSLIST, 16),
        (nv_abi_const::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION, 40),
        (
            nv_abi_const::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD,
            24,
        ),
        (nv_abi_const::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS, 4),
        (nv_abi_const::NV0000_CTRL_CMD_GPU_ATTACH_IDS, 132),
        (nv_abi_const::NV2080_CTRL_CMD_GPU_GET_ID, 4),
        (nv_abi_const::NV2080_CTRL_CMD_GPU_GET_PIDS, 32),
        (nv_abi_const::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS, 64),
    ] {
        let mut ctrl_buf = vec![0u8; NvRmControlHeader::WIRE_LEN + payload_len];
        NvRmControlHeader {
            h_client: 0x100,
            h_object: 0x100,
            cmd,
            flags: 0,
            params_size: payload_len as u32,
            status: 0,
        }
        .encode(&mut ctrl_buf[..NvRmControlHeader::WIRE_LEN]);
        mem.write_bytes(0x55_1800, &ctrl_buf).unwrap();
        let ctrl_iowr = nv_iowr(nv_abi_const::NV_ESC_RM_CONTROL, ctrl_buf.len() as u32);
        assert!(
            matches!(
                proxy.ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    ctrl_iowr,
                    0x55_1800,
                    ctrl_buf.len(),
                    mem.as_ref(),
                ),
                Err(PassthroughError::IoctlDenied { .. })
            ),
            "RM control 0x{cmd:x} must fail closed under DriverAbi"
        );
    }

    // -----------------------------------------------------------------------
    // 3. Untranslated `IoctlKind::Custom` frontend & UVM commands MUST fail
    //    closed under DriverAbi (both bare and `_IOWR('F', ...)` forms)!
    // -----------------------------------------------------------------------
    for (nr, sz) in [
        (nv_abi_const::NV_ESC_RM_VID_HEAP_CONTROL, 184usize),
        (nv_abi_const::NV_ESC_RM_SHARE, 24),
    ] {
        for req in [u64::from(nr), nv_iowr(nr, sz as u32)] {
            assert!(
                matches!(
                    proxy.ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        req,
                        0x55_2000,
                        sz,
                        mem.as_ref()
                    ),
                    Err(PassthroughError::IoctlDenied { .. })
                ),
                "untranslated frontend ioctl 0x{req:x} must fail closed under DriverAbi"
            );
        }
    }

    // Descriptor-bearing commands are translated now (see `fd_translation.rs`); a zeroed
    // struct (fd 0 / unassigned UUID / wrong size) must still fail before the broker.
    let before_fd_cmds = proxy.passthrough().dispatched_ioctl_count();
    for (nr, sz) in [
        (nv_abi_const::NV_ESC_IOCTL_XFER_CMD, 16usize),
        (nv_abi_const::NV_ESC_RM_ALLOC_MEMORY, 56),
        (nv_abi_const::NV_ESC_RM_DUP_OBJECT, 28),
        (nv_abi_const::NV_ESC_RM_MAP_MEMORY, 56),
        (nv_abi_const::NV_ESC_REGISTER_FD, 4),
    ] {
        for req in [u64::from(nr), nv_iowr(nr, sz as u32)] {
            assert!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        req,
                        0x55_2000,
                        sz,
                        mem.as_ref()
                    )
                    .is_err(),
                "zeroed frontend ioctl 0x{req:x} must fail closed"
            );
        }
    }
    for (cmd, sz) in [
        (nv_abi_const::UVM_MAP_EXTERNAL_ALLOCATION, 64usize),
        (nv_abi_const::UVM_MM_INITIALIZE, 8),
        (nv_abi_const::UVM_REGISTER_CHANNEL, 56),
        (nv_abi_const::UVM_REGISTER_GPU_VASPACE, 32),
    ] {
        assert!(
            proxy
                .ioctl(
                    IoctlCaller::Guest,
                    uvm.guest_fd,
                    u64::from(cmd),
                    0x55_2000,
                    sz,
                    mem.as_ref(),
                )
                .is_err(),
            "zeroed UVM ioctl 0x{cmd:x} must fail closed"
        );
    }
    assert_eq!(proxy.passthrough().dispatched_ioctl_count(), before_fd_cmds);

    // -----------------------------------------------------------------------
    // 4. `NV_ESC_RM_ALLOC` oversized payload (> `spec.max_payload` == 48 B)
    //    MUST be rejected with `ParamTooLarge` BEFORE touching broker!
    // -----------------------------------------------------------------------
    for (req, bad_len) in [
        (NV_ESC_RM_ALLOC, 49usize),
        (NV_ESC_RM_ALLOC, 4096),
        (nv_iowr(nv_abi_const::NV_ESC_RM_ALLOC, 64), 64),
    ] {
        assert!(
            matches!(
                proxy.ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    req,
                    0x55_2000,
                    bad_len,
                    mem.as_ref(),
                ),
                Err(PassthroughError::ParamTooLarge { len, max: 48 }) if len == bad_len
            ),
            "oversized NV_ESC_RM_ALLOC (req=0x{req:x}, len={bad_len}) must fail with ParamTooLarge(max=48)"
        );
    }

    assert_eq!(
        proxy.passthrough().dispatched_ioctl_count(),
        before_denied,
        "zero denied or oversized ioctls should have reached the broker"
    );

    // -----------------------------------------------------------------------
    // 5. `UVM_REGISTER_GPU (0x25)` AND `_IOWR('F', NV_ESC_RM_ALLOC, ...)` MUST
    //    be held by `SnapshotGate` when armed!
    // -----------------------------------------------------------------------
    proxy.arm_gate_after_locks(true).unwrap();

    let mut reg_gpu = [0u8; 40];
    reg_gpu[0..16].copy_from_slice(assigned_gpu.uuid.as_bytes());
    reg_gpu[24..28].copy_from_slice(&(-1i32).to_le_bytes());
    mem.write_bytes(0x55_3000, &reg_gpu).unwrap();
    let p_uvm = Arc::clone(&proxy);
    let m_uvm = Arc::clone(&mem);
    let uvm_done = Arc::new(AtomicBool::new(false));
    let uvm_done_bg = Arc::clone(&uvm_done);
    let uvm_thread = thread::spawn(move || {
        p_uvm
            .ioctl(
                IoctlCaller::Guest,
                uvm.guest_fd,
                u64::from(nv_abi_const::UVM_REGISTER_GPU),
                0x55_3000,
                40,
                m_uvm.as_ref(),
            )
            .unwrap();
        uvm_done_bg.store(true, Ordering::Release);
    });

    // Also spawn a thread issuing `_IOWR('F', NV_ESC_RM_ALLOC, 40)` for RootClient!
    let rm_alloc_40_iowr = nv_iowr(
        nv_abi_const::NV_ESC_RM_ALLOC,
        NvRmAllocParams::WIRE_LEN as u32,
    );
    let alloc_root = NvRmAllocParams {
        h_root: 0x9000,
        h_object_parent: 0x9000,
        h_object_new: 0x9000,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0x55_3100, &alloc_root.encode()).unwrap();
    let p_alloc = Arc::clone(&proxy);
    let m_alloc = Arc::clone(&mem);
    let alloc_done = Arc::new(AtomicBool::new(false));
    let alloc_done_bg = Arc::clone(&alloc_done);
    let alloc_thread = thread::spawn(move || {
        p_alloc
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                rm_alloc_40_iowr,
                0x55_3100,
                NvRmAllocParams::WIRE_LEN,
                m_alloc.as_ref(),
            )
            .unwrap();
        alloc_done_bg.store(true, Ordering::Release);
    });

    let wait_start = Instant::now();
    while proxy.gate().held_waiter_count() < 2 {
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "expected both UVM_REGISTER_GPU(0x25) and _IOWR(NV_ESC_RM_ALLOC) to block in SnapshotGate (held={})",
            proxy.gate().held_waiter_count()
        );
        thread::yield_now();
    }
    assert!(!uvm_done.load(Ordering::Acquire));
    assert!(!alloc_done.load(Ordering::Acquire));

    proxy.open_gate();
    uvm_thread.join().unwrap();
    alloc_thread.join().unwrap();
    assert!(uvm_done.load(Ordering::Acquire));
    assert!(alloc_done.load(Ordering::Acquire));

    // -----------------------------------------------------------------------
    // 6. Hopper & Blackwell (plus Turing/Ampere/Ada) compute classes MUST be
    //    classified as `RmObjectKind::ComputeContext` (NOT `MiscNonRestorable`)!
    // -----------------------------------------------------------------------
    let alloc_dev = NvRmAllocParams {
        h_root: 0x9000,
        h_object_parent: 0x9000,
        h_object_new: 0x9001,
        h_class: NV01_DEVICE_0,
        arg0: 0,
        ..Default::default()
    };
    mem.write_bytes(0x55_3200, &alloc_dev.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            rm_alloc_40_iowr,
            0x55_3200,
            NvRmAllocParams::WIRE_LEN,
            mem.as_ref(),
        )
        .unwrap();

    let compute_classes = [
        nv_abi_const::TURING_COMPUTE_A,
        nv_abi_const::AMPERE_COMPUTE_A,
        nv_abi_const::AMPERE_COMPUTE_B,
        nv_abi_const::ADA_COMPUTE_A,
        nv_abi_const::HOPPER_COMPUTE_A,
        nv_abi_const::BLACKWELL_COMPUTE_A,
        nv_abi_const::BLACKWELL_COMPUTE_B,
    ];
    for (idx, class_id) in compute_classes.iter().enumerate() {
        let obj_handle = 0x9100 + idx as u32;
        let alloc_ctx = NvRmAllocParams {
            h_root: 0x9000,
            h_object_parent: 0x9001,
            h_object_new: obj_handle,
            h_class: class_id.raw(),
            ..Default::default()
        };
        mem.write_bytes(0x55_3300, &alloc_ctx.encode()).unwrap();
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                rm_alloc_40_iowr,
                0x55_3300,
                NvRmAllocParams::WIRE_LEN,
                mem.as_ref(),
            )
            .unwrap();
        let kind = proxy.with_object_tree(|t| {
            t.get(RmClientHandle(0x9000), RmObjectHandle(obj_handle))
                .expect("allocated compute context must be tracked in RmObjectTree")
                .kind
        });
        assert_eq!(
            kind,
            RmObjectKind::ComputeContext,
            "compute class {class_id} must classify as ComputeContext, not MiscNonRestorable"
        );
    }
    assert!(
        proxy.check_checkpointable().is_ok(),
        "Hopper/Blackwell compute contexts must NOT block checkpointability"
    );
}

#[test]
fn cuda_plain_rm_classes_are_checkpointable_and_debugger_checks_client() {
    use rvisor_warden_gpu::abi::NvHandle;
    use rvisor_warden_gpu::abi::structs::{
        Nv0000CtrlGpuGetIdInfoV2Params, Nv0080AllocParameters, Nv83deAllocParameters,
        Nv503cAllocParameters, NvConfidentialComputeAllocParams,
    };

    let rig = real_rm::Rig::new();
    let client = rig.client();

    let id_info = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: rig.virtual_gpu_id(),
        ..Default::default()
    };
    rig.control(
        client,
        client,
        nv_abi_const::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        &id_info.to_bytes(),
    )
    .ok();

    let device = 0xD000;
    let subdevice = 0xD001;
    let dev_params = Nv0080AllocParameters::default().to_bytes();
    assert_eq!(
        rig.alloc(
            client,
            client,
            device,
            nv_abi_const::NV01_DEVICE_0.raw(),
            Some(&dev_params),
        )
        .handle(),
        device
    );
    assert_eq!(
        rig.alloc(
            client,
            device,
            subdevice,
            nv_abi_const::NV20_SUBDEVICE_0.raw(),
            Some(&[0; 4]),
        )
        .handle(),
        subdevice
    );

    let cc_params = NvConfidentialComputeAllocParams::default().to_bytes();
    let p2p_params = Nv503cAllocParameters::default().to_bytes();
    let dbg_params = Nv83deAllocParameters {
        h_app_client: NvHandle(client),
        ..Default::default()
    }
    .to_bytes();

    let foreign_dbg = Nv83deAllocParameters {
        h_app_client: NvHandle(0xBAD0),
        ..Default::default()
    }
    .to_bytes();
    let before = rig.dispatched();
    assert!(
        rig.alloc(
            client,
            device,
            0xD013,
            nv_abi_const::GT200_DEBUGGER.raw(),
            Some(&foreign_dbg),
        )
        .ret
        .is_err()
    );
    assert!(
        rig.alloc(
            client,
            device,
            0xD013,
            nv_abi_const::GT200_DEBUGGER.raw(),
            None,
        )
        .ret
        .is_err()
    );
    assert_eq!(rig.dispatched(), before);

    let cases: &[(u32, u32, ClassId, &[u8])] = &[
        (
            client,
            0xD010,
            nv_abi_const::NV_CONFIDENTIAL_COMPUTE,
            &cc_params,
        ),
        (subdevice, 0xD011, nv_abi_const::NV2081_BINAPI, &[0; 4]),
        (
            subdevice,
            0xD012,
            nv_abi_const::NV50_THIRD_PARTY_P2P,
            &p2p_params,
        ),
        (device, 0xD013, nv_abi_const::GT200_DEBUGGER, &dbg_params),
    ];
    for &(parent, handle, class, params) in cases {
        let a = rig.alloc(client, parent, handle, class.raw(), Some(params));
        assert_eq!((a.ret, a.out.status), (Ok(0), 0), "{class}");
        let kind = rig.proxy.with_object_tree(|t| {
            t.get(RmClientHandle(client), RmObjectHandle(handle))
                .expect("allocated object must be tracked")
                .kind
        });
        assert_eq!(kind, RmObjectKind::ComputeContext, "{class}");
    }
    assert!(rig.proxy.check_checkpointable().is_ok());
}

#[test]
fn nvidia_proxy_wired_to_generated_driver_abi_versions() {
    let make_gpu = || HostGpuConfig {
        host_minor: 0,
        host_gpu_id: 0x0000_0100,
        pci_domain: 0,
        pci_bus: 1,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2B85,
        model_name: "NVIDIA GeForce RTX 5090".into(),
        driver_version: "620.70.10".into(),
        uuid: GpuUuid([0x59; 16]),
        total_vram_bytes: 32 * 1024 * 1024 * 1024,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    };

    // 1. Qualification enforcement: unqualified 570.172.08 fails unless opted in; unknown fails.
    assert_eq!(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![make_gpu()]),
            vec![make_gpu()],
            CapabilityMask::DEFAULT_COMPUTE,
            "570.172.08",
            false,
        )
        .err(),
        Some(AbiError::UnqualifiedDriver(DriverVersion::new(570, 172, 8)))
    );
    assert!(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![make_gpu()]),
            vec![make_gpu()],
            CapabilityMask::DEFAULT_COMPUTE,
            "570.172.08",
            true,
        )
        .is_ok()
    );
    assert_eq!(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![make_gpu()]),
            vec![make_gpu()],
            CapabilityMask::DEFAULT_COMPUTE,
            "999.0.0",
            true,
        )
        .err(),
        Some(AbiError::UnsupportedDriver(DriverVersion::new(999, 0, 0)))
    );

    // 2. Compare R550 (`550.54.15`) vs R620 (`620.70.10`) through NvidiaProxy!
    let proxy_550 = NvidiaProxy::with_driver_version_str(
        MockNvidiaBroker::new(vec![make_gpu()]),
        vec![make_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
        "550.54.15",
        false,
    )
    .unwrap();
    let proxy_620 = NvidiaProxy::with_driver_version_str(
        MockNvidiaBroker::new(vec![make_gpu()]),
        vec![make_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
        "620.70.10",
        false,
    )
    .unwrap();
    assert_eq!(
        proxy_550.driver_abi().unwrap().version(),
        DriverVersion::new(550, 54, 15)
    );
    assert_eq!(
        proxy_620.driver_abi().unwrap().version(),
        DriverVersion::new(620, 70, 10)
    );

    // Blackwell compute class is present in R620, absent in R550!
    assert!(
        proxy_550
            .check_abi_rm_alloc(nv_abi_const::BLACKWELL_COMPUTE_A, 16)
            .is_err()
    );
    assert!(
        proxy_620
            .check_abi_rm_alloc(nv_abi_const::BLACKWELL_COMPUTE_A, 16)
            .is_ok()
    );

    // Unbounded debug controls (`NV83DE_CTRL_CMD_DEBUG_READ/WRITE_MEMORY`) are ALWAYS denied!
    for cmd in [
        nv_abi_const::NV83DE_CTRL_CMD_DEBUG_READ_MEMORY,
        nv_abi_const::NV83DE_CTRL_CMD_DEBUG_WRITE_MEMORY,
    ] {
        assert!(matches!(
            proxy_620.check_abi_rm_control(cmd, 32),
            Err(AbiError::UnboundedControlDenied { .. })
        ));
    }

    // End-to-end ioctl dispatch through ABI-wired NvidiaProxy (R620):
    let ctl = proxy_620.open_ctl(0).unwrap();
    let mem = AtomicGuestMemory::new(0x50_0000, 16 * 1024);

    // Real ABI RM control `NV2080_CTRL_CMD_MC_GET_ARCH_INFO` succeeds with valid size,
    // and fails with `ParamTooLarge` when payload exceeds Clang-extracted `max_payload`!
    let arch_spec = proxy_620
        .driver_abi()
        .unwrap()
        .rm_control(nv_abi_const::NV2080_CTRL_CMD_MC_GET_ARCH_INFO)
        .unwrap();
    let ok_payload = vec![0u8; arch_spec.max_payload as usize];
    let mut req_buf = vec![0u8; NvRmControlHeader::WIRE_LEN + ok_payload.len()];
    NvRmControlHeader {
        h_client: 0x100,
        h_object: 0x200,
        cmd: nv_abi_const::NV2080_CTRL_CMD_MC_GET_ARCH_INFO,
        flags: 0,
        params_size: ok_payload.len() as u32,
        status: 0,
    }
    .encode(&mut req_buf[..NvRmControlHeader::WIRE_LEN]);
    mem.write_bytes(0x50_0000, &req_buf).unwrap();
    proxy_620
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x50_0000,
            req_buf.len(),
            &mem,
        )
        .unwrap();

    // Oversized payload (+4 bytes over `spec.max_payload`) is rejected by DriverAbi!
    let bad_len = arch_spec.max_payload as usize + 4;
    let mut bad_buf = vec![0u8; NvRmControlHeader::WIRE_LEN + bad_len];
    NvRmControlHeader {
        h_client: 0x100,
        h_object: 0x200,
        cmd: nv_abi_const::NV2080_CTRL_CMD_MC_GET_ARCH_INFO,
        flags: 0,
        params_size: bad_len as u32,
        status: 0,
    }
    .encode(&mut bad_buf[..NvRmControlHeader::WIRE_LEN]);
    mem.write_bytes(0x50_1000, &bad_buf).unwrap();
    assert!(matches!(
        proxy_620.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x50_1000,
            bad_buf.len(),
            &mem,
        ),
        Err(PassthroughError::ParamTooLarge { .. })
    ));

    // Graphics-only RM alloc (`AMPERE_B`) denied on DEFAULT_COMPUTE sandbox;
    // Unknown RM class (`0xDEAD_BEEF`) denied by generated table BEFORE broker!
    let bad_class = NvRmAllocParams {
        h_root: 0x10,
        h_object_parent: 0x10,
        h_object_new: 0x11,
        h_class: ClassId::new(0xDEAD_BEEF).raw(),
        ..Default::default()
    };
    mem.write_bytes(0x50_2000, &bad_class.encode()).unwrap();
    assert!(matches!(
        proxy_620.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x50_2000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::IoctlDenied { .. })
    ));

    // Frontend `NV_ESC_CARD_INFO` on an ABI-wired proxy takes exactly the driver's 2304 B.
    let card_info = |len| {
        proxy_620.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0x50_3000,
            len,
            &mem,
        )
    };
    assert!(matches!(
        card_info(1024),
        Err(PassthroughError::ValidationFailed(_))
    ));
    card_info(2304).unwrap();
}

#[test]
fn nvidia_proxy_uvm_register_gpu_rm_ctrl_fd_and_ioc_size_hardening() {
    use rvisor_warden_gpu::nvidia::MigSliceAssignment;

    let host_uuid = GpuUuid([0xAA; 16]);
    let mig_uuid = GpuUuid([0xBB; 16]);
    let foreign_uuid = GpuUuid([0xCC; 16]);

    let gpu = HostGpuConfig {
        host_minor: 0,
        host_gpu_id: 0x0000_0100,
        pci_domain: 0,
        pci_bus: 1,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2B85,
        model_name: "NVIDIA GeForce RTX 5090".into(),
        driver_version: "620.70.10".into(),
        uuid: host_uuid,
        total_vram_bytes: 32 * 1024 * 1024 * 1024,
        mig_slice: Some(MigSliceAssignment {
            gi_id: 1,
            ci_id: 0,
            gi_cap_minor: 20,
            ci_cap_minor: 21,
            slice_profile: "1g.16gb".into(),
            mig_uuid,
            memory_bytes: 16 * 1024 * 1024 * 1024,
        }),
        guest_uuid: None,
        guest_pci: None,
    };

    let proxy = NvidiaProxy::with_driver_version_str(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
        "620.70.10",
        false,
    )
    .unwrap();
    let uvm = proxy.open_uvm(2).unwrap();
    let ctl = proxy.open_ctl(2).unwrap();
    let mem = AtomicGuestMemory::new(0x56_0000, 16 * 1024);

    // 1. `UVM_REGISTER_GPU` (0x25) with unassigned UUID -> DeviceNotAssigned.
    let mut reg = [0u8; 40];
    reg[0..16].copy_from_slice(foreign_uuid.as_bytes());
    reg[24..28].copy_from_slice(&(-1i32).to_le_bytes());
    mem.write_bytes(0x56_0000, &reg).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            u64::from(nv_abi_const::UVM_REGISTER_GPU),
            0x56_0000,
            40,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // Raw physical `host_uuid` on a MIG-assigned GPU must also be rejected.
    reg[0..16].copy_from_slice(host_uuid.as_bytes());
    mem.write_bytes(0x56_0000, &reg).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            u64::from(nv_abi_const::UVM_REGISTER_GPU),
            0x56_0000,
            40,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 2. A `rmCtrlFd` that is not an open frontend descriptor (0, 42, the UVM fd) fails
    // closed so untrusted FD numbers never reach `nvidia-uvm`'s `fget(params->rmCtrlFd)`.
    for bad_fd in [0i32, 42i32, uvm.guest_fd.0 as i32] {
        reg[0..16].copy_from_slice(mig_uuid.as_bytes());
        reg[24..28].copy_from_slice(&bad_fd.to_le_bytes());
        mem.write_bytes(0x56_0000, &reg).unwrap();
        assert!(
            matches!(
                proxy.ioctl(
                    IoctlCaller::Guest,
                    uvm.guest_fd,
                    u64::from(nv_abi_const::UVM_REGISTER_GPU),
                    0x56_0000,
                    40,
                    &mem,
                ),
                Err(PassthroughError::ValidationFailed(_) | PassthroughError::UnknownGuestFd(_))
            ),
            "UVM_REGISTER_GPU must reject rmCtrlFd={bad_fd} fail-closed"
        );
    }

    // Truncated `rmCtrlFd` (26 B) must also fail closed.
    mem.write_bytes(0x56_0000, &reg[..26]).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            u64::from(nv_abi_const::UVM_REGISTER_GPU),
            0x56_0000,
            26,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 3. Assigned `mig_uuid` + `rmCtrlFd == -1` succeeds; copy-out restores the guest's
    // `mig_uuid` (never the translated `host_uuid`).
    reg[0..16].copy_from_slice(mig_uuid.as_bytes());
    reg[24..28].copy_from_slice(&(-1i32).to_le_bytes());
    mem.write_bytes(0x56_0000, &reg).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            u64::from(nv_abi_const::UVM_REGISTER_GPU),
            0x56_0000,
            40,
            &mem,
        )
        .unwrap();
    let mut after = [0u8; 40];
    mem.read_bytes(0x56_0000, &mut after).unwrap();
    assert_eq!(
        &after[0..16],
        mig_uuid.as_bytes(),
        "copy-out must not leak the translated host_uuid into guest memory"
    );

    // 4. `UVM_UNREGISTER_CHANNEL` carries `gpu_uuid` (R550..R580): a UUID that is not
    // an assigned GPU's fails closed.
    let proxy_550 = NvidiaProxy::with_driver_version_str(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
        "550.54.15",
        false,
    )
    .unwrap();
    let uvm_550 = proxy_550.open_uvm(2).unwrap();
    mem.write_bytes(0x56_1000, &[0x77; 16]).unwrap();
    assert!(matches!(
        proxy_550.ioctl(
            IoctlCaller::Guest,
            uvm_550.guest_fd,
            u64::from(nv_abi_const::UVM_UNREGISTER_CHANNEL),
            0x56_1000,
            28,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 5. `_IOC`-encoded frontend request whose `_IOC_SIZE` exceeds `param_len`
    // is rejected before broker dispatch.
    let oversized_ioc = (3u64 << 30)
        | (2048u64 << 16)
        | (u64::from(nv_abi_const::NV_IOCTL_MAGIC) << 8)
        | NV_ESC_CARD_INFO;
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            oversized_ioc,
            0x56_2000,
            1024,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn gpuio_broker_transport_ioctl_staged_patches_fd_on_broker_copy_and_restores_bytes() {
    use rvisor_warden_gpu::passthrough::{FdPatch, StagedIoctl};
    use std::io::Write;
    use std::os::fd::AsFd;

    const FIONREAD: u64 = 0x541B;
    let dir = TempDir::new("gpuio-staged");
    let child = BrokerChild::spawn(&dir, next_test_arena_base(), 2 * 1024 * 1024, "/dev");
    let t = GpuioBrokerTransport::attach_active(child.socket_path()).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"abc").unwrap();
    let pipe = t.import_borrowed_fd(reader.as_fd()).unwrap();
    let null = t.open_device("/dev/null", 2).unwrap();

    // `FIONREAD` writes the readable byte count at offset 0 of the broker's private copy;
    // the descriptor field (4..8) and nested pointer field (8..16) come back as given.
    let mut primary = vec![0xEEu8; 16];
    primary[4..8].copy_from_slice(&77i32.to_le_bytes());
    let mut staged = StagedIoctl {
        primary: primary.clone(),
        nested: Some((8, vec![1, 2, 3, 4])),
        fd_patch: Some(FdPatch {
            offset: 4,
            fd: null,
        }),
    };
    assert_eq!(t.ioctl_staged(pipe, FIONREAD, &mut staged).unwrap(), 0);
    assert_eq!(&staged.primary[0..4], &3i32.to_le_bytes());
    assert_eq!(&staged.primary[4..], &primary[4..]);
    assert_eq!(staged.nested, Some((8, vec![1, 2, 3, 4])));

    staged.fd_patch = Some(FdPatch {
        offset: 4,
        fd: BrokerFdId(9999),
    });
    assert!(matches!(
        t.ioctl_staged(pipe, FIONREAD, &mut staged),
        Err(PassthroughError::UnknownBrokerFd(BrokerFdId(9999)))
    ));
    staged.fd_patch = None;
    assert_eq!(t.ioctl_staged(pipe, FIONREAD, &mut staged).unwrap(), 0);
    t.detach().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn gpuio_broker_transport_end_to_end_control_and_upgrade_on_dev_null() {
    let dir = TempDir::new("gpuio-transport");
    let arena_base = next_test_arena_base();
    let mut child = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, "/dev");

    let t_a = GpuioBrokerTransport::attach_active(child.socket_path()).unwrap();
    assert_eq!(t_a.arena_base(), arena_base);
    assert_eq!(t_a.arena_capacity(), 2 * 1024 * 1024);
    assert_eq!(t_a.role(), WardenRole::Active);
    assert_eq!(t_a.ping(0xCAFE_BABE).unwrap(), 0xCAFE_BABE);

    let null_fd = t_a.open_device("/dev/null", 2).unwrap();
    let exported_token = t_a.export_fd(null_fd).unwrap();
    let imported_fd = t_a.import_fd(exported_token).unwrap();
    assert_ne!(imported_fd, null_fd);
    let _owned = t_a.take_local_fd(exported_token).unwrap();

    // Two-phase standby attach -> commit_active -> demoted rejection -> detach.
    let t_b = GpuioBrokerTransport::attach_standby(child.socket_path()).unwrap();
    assert_eq!(t_b.role(), WardenRole::Standby);
    assert!(matches!(
        t_b.close_fd(imported_fd),
        Err(PassthroughError::StandbyRoleViolation(_))
    ));
    let epoch = t_b.commit_active().unwrap();
    assert_eq!(epoch, 2);
    assert!(matches!(
        t_a.close_fd(imported_fd),
        Err(PassthroughError::BrokerNotActive(_))
    ));
    t_a.detach().unwrap();

    t_b.close_fd(imported_fd).unwrap();
    t_b.close_fd(null_fd).unwrap();
    t_b.detach().unwrap();

    let status = child.wait_exit_within(Duration::from_secs(5));
    assert!(
        status.success(),
        "broker child did not exit cleanly: {status}"
    );
}

// ===========================================================================
// 2. Live RTX 5090 `/dev/dxg` Hardware Tests (auto-skip if `/dev/dxg` absent)
// ===========================================================================

#[cfg(target_os = "linux")]
fn has_live_dxg() -> bool {
    Path::new(DXG_DEVICE_PATH).exists()
}

/// Discovers all host `/dev/dxg` adapters via a live broker, returning
/// `(primary_discrete_or_best_luid, optional_unassigned_other_luid, total_host_count)`.
#[cfg(target_os = "linux")]
fn discover_live_rtx_and_other_luid(
    transport: &GpuioBrokerTransport,
) -> (WinLuid, Option<WinLuid>, usize) {
    let probe_fd = transport
        .open_device(DXG_DEVICE_PATH, 2)
        .expect("open /dev/dxg for host adapter discovery");
    let adapters = probe_host_adapters(transport, probe_fd).expect("probe host /dev/dxg adapters");
    transport.close_fd(probe_fd).expect("close probe /dev/dxg");
    assert!(
        !adapters.is_empty(),
        "expected at least 1 host /dev/dxg adapter"
    );

    // Prefer the discrete adapter (RTX 5090 sets `hybrid_discrete() == true`),
    // falling back to the adapter with the highest local VRAM budget.
    let primary_idx = adapters
        .iter()
        .position(|a| a.adapter_type.hybrid_discrete())
        .unwrap_or_else(|| {
            adapters
                .iter()
                .enumerate()
                .max_by_key(|(_, a)| a.local_vram_budget)
                .map_or(0, |(idx, _)| idx)
        });
    let primary_luid = adapters[primary_idx].luid;
    let other_luid = adapters
        .iter()
        .enumerate()
        .find(|&(idx, _)| idx != primary_idx)
        .map(|(_, a)| a.luid);
    (primary_luid, other_luid, adapters.len())
}

/// Test 1: Live RTX 5090 enumeration, multi-adapter LUID isolation, adapter/VRAM
/// queries, feature query, and device create/destroy lifecycle.
#[cfg(target_os = "linux")]
#[test]
fn live_rtx5090_dxg_enumeration_luid_isolation_and_lifecycle() {
    if !has_live_dxg() {
        eprintln!(
            "skipping live_rtx5090_dxg_enumeration_luid_isolation_and_lifecycle: /dev/dxg absent"
        );
        return;
    }

    let dir = TempDir::new("live-dxg-enum");
    let arena_base = next_test_arena_base();
    let mut broker_child = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, DXG_DEVICE_PATH);
    let arena_end = arena_base + 4 * 1024 * 1024;

    let transport = GpuioBrokerTransport::attach_active(broker_child.socket_path()).unwrap();
    let (rtx_luid, other_luid, host_count) = discover_live_rtx_and_other_luid(&transport);

    let proxy = DxgProxy::new(transport, vec![rtx_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x10_0000, 32 * 1024);

    // 1. Count-only LX_DXENUMADAPTERS3 must return `adapter_count == 1` even when host has >= 2!
    let count_req = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 0,
        reserved: 0,
        adapters: 0,
    };
    mem.write_bytes(0x10_0000, &count_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXENUMADAPTERS3, 0x10_0000, &mem).unwrap(), 0);
    let mut ea_raw = [0u8; D3dkmtEnumAdapters3::WIRE_LEN];
    mem.read_bytes(0x10_0000, &mut ea_raw).unwrap();
    let count_out = D3dkmtEnumAdapters3::from_bytes(&ea_raw).unwrap();
    assert_eq!(
        count_out.adapter_count, 1,
        "guest must observe exactly 1 assigned adapter (host has {host_count})"
    );
    assert_eq!(proxy.tracked_adapter_count(), 0);

    // 2. Full LX_DXENUMADAPTERS3 returns ONLY the assigned RTX 5090 LUID, closes any
    //    unassigned host adapter handles, and preserves guest pointer (zero broker-VA leak).
    let guest_adapters_ptr = 0x10_1000u64;
    let enum_req = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: 8,
        reserved: 0,
        adapters: guest_adapters_ptr,
    };
    mem.write_bytes(0x10_0000, &enum_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXENUMADAPTERS3, 0x10_0000, &mem).unwrap(), 0);
    mem.read_bytes(0x10_0000, &mut ea_raw).unwrap();
    let enum_out = D3dkmtEnumAdapters3::from_bytes(&ea_raw).unwrap();
    assert_eq!(enum_out.adapter_count, 1);
    assert_eq!(enum_out.adapters, guest_adapters_ptr);

    let mut info_raw = [0u8; D3dkmtAdapterInfo::WIRE_LEN];
    mem.read_bytes(guest_adapters_ptr, &mut info_raw).unwrap();
    let adapter_info = D3dkmtAdapterInfo::from_bytes(&info_raw).unwrap();
    assert_eq!(adapter_info.adapter_luid, rtx_luid);
    assert!(!adapter_info.adapter_handle.is_null());
    let adapter = adapter_info.adapter_handle;
    assert_eq!(proxy.tracked_adapter_count(), 1);

    // 3. Multi-adapter isolation: LX_DXOPENADAPTERFROMLUID on the unassigned second adapter
    //    MUST be rejected with PermissionDenied (EACCES) before touching the broker!
    if let Some(unassigned) = other_luid {
        let before = proxy.dispatched_ioctl_count();
        let bad_open = D3dkmtOpenAdapterFromLuid {
            adapter_luid: unassigned,
            adapter_handle: D3dkmtHandle::NULL,
        };
        mem.write_bytes(0x10_2000, &bad_open.to_bytes()).unwrap();
        let err = proxy
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x10_2000, &mem)
            .unwrap_err();
        assert_eq!(err, DxgError::PermissionDenied { luid: unassigned });
        assert_eq!(err.errno(), Errno::EACCES.raw());
        assert_eq!(proxy.dispatched_ioctl_count(), before);
    }

    // 4. LX_DXQUERYADAPTERINFO (ADAPTERTYPE + DRIVERVERSION) on live RTX 5090.
    let type_guest_ptr = 0x10_2100u64;
    let qai_type = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: type_guest_ptr,
        private_data_size: 4,
        _pad: 0,
    };
    mem.write_bytes(0x10_2080, &qai_type.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x10_2080, &mem).unwrap(),
        0
    );
    let mut qai_out_raw = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
    mem.read_bytes(0x10_2080, &mut qai_out_raw).unwrap();
    assert_eq!(
        D3dkmtQueryAdapterInfo::from_bytes(&qai_out_raw)
            .unwrap()
            .private_data,
        type_guest_ptr
    );
    let mut at_raw = [0u8; 4];
    mem.read_bytes(type_guest_ptr, &mut at_raw).unwrap();
    let adapter_type = D3dkmtAdapterType::from_bytes(&at_raw).unwrap();
    assert!(
        adapter_type.render_supported(),
        "live RTX adapter must report render_supported=true (got 0x{:x})",
        adapter_type.value
    );

    let drv_guest_ptr = 0x10_2200u64;
    let qai_drv = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_DRIVERVERSION,
        private_data: drv_guest_ptr,
        private_data_size: 4,
        _pad: 0,
    };
    mem.write_bytes(0x10_2180, &qai_drv.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x10_2180, &mem).unwrap(),
        0
    );
    let mut drv_raw = [0u8; 4];
    mem.read_bytes(drv_guest_ptr, &mut drv_raw).unwrap();
    let wddm_ver = u32::from_le_bytes(drv_raw);
    assert!(
        wddm_ver >= 2000,
        "expected valid WDDM driver version >= 2000, got {wddm_ver}"
    );

    // 5. LX_DXQUERYVIDEOMEMORYINFO (live RTX 5090 local VRAM budget).
    let qvmi_req = D3dkmtQueryVideoMemoryInfo {
        process: 0,
        adapter,
        memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
        ..Default::default()
    };
    mem.write_bytes(0x10_2300, &qvmi_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(LX_DXQUERYVIDEOMEMORYINFO, 0x10_2300, &mem)
            .unwrap(),
        0
    );
    let mut qvmi_raw = [0u8; D3dkmtQueryVideoMemoryInfo::WIRE_LEN];
    mem.read_bytes(0x10_2300, &mut qvmi_raw).unwrap();
    let qvmi_out = D3dkmtQueryVideoMemoryInfo::from_bytes(&qvmi_raw).unwrap();
    assert!(
        qvmi_out.budget > 1024 * 1024 * 1024,
        "expected live RTX local VRAM budget > 1 GiB, got {} bytes",
        qvmi_out.budget
    );

    // 6. LX_ISFEATUREENABLED (HWSCH).
    let ife_req = D3dkmtIsFeatureEnabled {
        adapter,
        feature_id: DXGK_FEATURE_HWSCH,
        ..Default::default()
    };
    mem.write_bytes(0x10_2400, &ife_req.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_ISFEATUREENABLED, 0x10_2400, &mem).unwrap(),
        0
    );
    let mut ife_raw = [0u8; D3dkmtIsFeatureEnabled::WIRE_LEN];
    mem.read_bytes(0x10_2400, &mut ife_raw).unwrap();
    let ife_out = D3dkmtIsFeatureEnabled::from_bytes(&ife_raw).unwrap();
    assert!(ife_out.result.known_feature());

    // 7. LX_DXCREATEDEVICE + LX_DXDESTROYDEVICE + LX_DXCLOSEADAPTER.
    let cd_req = D3dkmtCreateDevice {
        adapter,
        ..Default::default()
    };
    mem.write_bytes(0x10_2500, &cd_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXCREATEDEVICE, 0x10_2500, &mem).unwrap(), 0);
    let mut cd_raw = [0u8; D3dkmtCreateDevice::WIRE_LEN];
    mem.read_bytes(0x10_2500, &mut cd_raw).unwrap();
    let device = D3dkmtCreateDevice::from_bytes(&cd_raw).unwrap().device;
    assert!(!device.is_null());
    assert_eq!(proxy.tracked_device_count(), 1);

    let dd_req = D3dkmtDestroyDevice { device };
    mem.write_bytes(0x10_2600, &dd_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXDESTROYDEVICE, 0x10_2600, &mem).unwrap(), 0);
    assert_eq!(proxy.tracked_device_count(), 0);

    let ca_req = D3dkmtCloseAdapter {
        adapter_handle: adapter,
    };
    mem.write_bytes(0x10_2700, &ca_req.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXCLOSEADAPTER, 0x10_2700, &mem).unwrap(), 0);
    assert_eq!(proxy.tracked_adapter_count(), 0);

    // Also verify direct LX_DXOPENADAPTERFROMLUID on the assigned LUID works & closes cleanly.
    let ok_open = D3dkmtOpenAdapterFromLuid {
        adapter_luid: rtx_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x10_2800, &ok_open.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x10_2800, &mem)
            .unwrap(),
        0
    );
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x10_2800, &mut open_raw).unwrap();
    let adapter2 = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;
    assert!(!adapter2.is_null());
    mem.write_bytes(
        0x10_2900,
        &D3dkmtCloseAdapter {
            adapter_handle: adapter2,
        }
        .to_bytes(),
    )
    .unwrap();
    assert_eq!(proxy.ioctl(LX_DXCLOSEADAPTER, 0x10_2900, &mem).unwrap(), 0);

    // Verify zero broker arena VA leakage anywhere in guest memory.
    let mut dump = vec![0u8; mem.len()];
    mem.read_bytes(mem.base_addr(), &mut dump).unwrap();
    for w in dump.windows(8) {
        let val = u64::from_le_bytes(w.try_into().unwrap());
        assert!(
            !(arena_base..arena_end).contains(&val),
            "broker arena VA 0x{val:x} leaked into guest memory"
        );
    }

    proxy.close().unwrap();
    proxy.into_broker().detach().unwrap();
    let status = broker_child.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "broker child exit status: {status}");
}

/// Test 2: Live RTX 5090 TOCTOU concurrent-mutator assault.
///
/// Hammers guest memory with a hostile mutator thread flipping
/// `d3dkmt_queryadapterinfo` pointer, size, and handle bytes while executing
/// 400 live `/dev/dxg` ioctls through `DxgProxy` + real `rvisor-warden-gpuio`
/// broker -> 0 panics, 0 broker-VA leaks, 0 crashes.
#[cfg(target_os = "linux")]
#[test]
fn live_rtx5090_dxg_toctou_concurrent_mutator_assault() {
    if !has_live_dxg() {
        eprintln!("skipping live_rtx5090_dxg_toctou_concurrent_mutator_assault: /dev/dxg absent");
        return;
    }

    let dir = TempDir::new("live-dxg-toctou");
    let arena_base = next_test_arena_base();
    let arena_size = 4 * 1024 * 1024;
    let arena_end = arena_base + arena_size as u64;
    let mut broker_child = BrokerChild::spawn(&dir, arena_base, arena_size, DXG_DEVICE_PATH);

    let transport = GpuioBrokerTransport::attach_active(broker_child.socket_path()).unwrap();
    let (rtx_luid, _, _) = discover_live_rtx_and_other_luid(&transport);

    let proxy = Arc::new(DxgProxy::new(transport, vec![rtx_luid]));
    proxy.open().unwrap();

    let mem = Arc::new(AtomicGuestMemory::new(0x20_0000, 16 * 1024));
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: rtx_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x20_0000, &open_req.to_bytes()).unwrap();
    proxy
        .ioctl(LX_DXOPENADAPTERFROMLUID, 0x20_0000, mem.as_ref())
        .unwrap();
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x20_0000, &mut open_raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;

    let valid_qai = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x20_1000,
        private_data_size: 4,
        _pad: 0,
    }
    .to_bytes();
    let hostile_qai_forged_huge = D3dkmtQueryAdapterInfo {
        adapter: D3dkmtHandle::new(0xDEAD_BEEF),
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0xFFFF_FFFF_FFFF_0000,
        private_data_size: 16 * 1024 * 1024,
        _pad: 0,
    }
    .to_bytes();
    let hostile_qai_null_ptr = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0,
        private_data_size: 4,
        _pad: 0,
    }
    .to_bytes();

    let req_addr = 0x20_0100u64;
    mem.write_bytes(req_addr, &valid_qai).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mutations = Arc::new(AtomicU64::new(0));

    let m_mem = Arc::clone(&mem);
    let m_stop = Arc::clone(&stop);
    let m_cnt = Arc::clone(&mutations);
    let mutator = thread::spawn(move || {
        let mut iter = 0u64;
        while !m_stop.load(Ordering::Relaxed) {
            let bytes = match iter % 3 {
                0 => &hostile_qai_forged_huge,
                1 => &hostile_qai_null_ptr,
                _ => &valid_qai,
            };
            let _ = m_mem.write_bytes(req_addr, bytes);
            iter += 1;
        }
        m_cnt.store(iter, Ordering::Release);
    });

    let mut ok_count = 0u64;
    let mut rejected_count = 0u64;
    let mut total_calls = 0u64;
    while ok_count < 300 || total_calls < 400 {
        total_calls += 1;
        let _ = mem.write_bytes(req_addr, &valid_qai);
        match proxy.ioctl(LX_DXQUERYADAPTERINFO, req_addr, mem.as_ref()) {
            Ok(0) => {
                ok_count += 1;
                // Check guest pointer slot immediately for broker VA leakage.
                let mut cur = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
                mem.read_bytes(req_addr, &mut cur).unwrap();
                let ptr_field = u64::from_le_bytes(cur[8..16].try_into().unwrap());
                assert!(
                    !(arena_base..arena_end).contains(&ptr_field),
                    "broker arena VA 0x{ptr_field:x} leaked into guest memory during TOCTOU assault!"
                );
            }
            Err(
                DxgError::UnknownAdapterHandle(_)
                | DxgError::NestedBufferTooLarge { .. }
                | DxgError::InvalidArgument(_)
                | DxgError::Passthrough(PassthroughError::GuestMemoryFault { .. })
                | DxgError::Passthrough(PassthroughError::BrokerErrno { .. }),
            ) => {
                rejected_count += 1;
            }
            other => panic!("unexpected live /dev/dxg TOCTOU outcome: {other:?}"),
        }
        // Safety ceiling so even under extreme contention the test always terminates promptly.
        if total_calls >= 10_000 {
            break;
        }
    }

    stop.store(true, Ordering::Release);
    mutator.join().unwrap();

    let total_muts = mutations.load(Ordering::Acquire);
    assert_eq!(ok_count + rejected_count, total_calls);
    assert!(
        ok_count >= 300,
        "expected >= 300 live RTX 5090 ioctls to succeed during assault (ok={ok_count}, rej={rejected_count})"
    );
    assert!(
        total_muts > 1_000,
        "expected hostile mutator to actively race guest memory (mutations={total_muts})"
    );

    // Final full-memory scan for zero broker VA leaks.
    let mut dump = vec![0u8; mem.len()];
    mem.read_bytes(mem.base_addr(), &mut dump).unwrap();
    for w in dump.windows(8) {
        let val = u64::from_le_bytes(w.try_into().unwrap());
        assert!(
            !(arena_base..arena_end).contains(&val),
            "broker arena VA 0x{val:x} leaked into guest memory!"
        );
    }

    // Cleanly close adapter, close `/dev/dxg`, detach, and verify broker exit 0.
    mem.write_bytes(
        0x20_0500,
        &D3dkmtCloseAdapter {
            adapter_handle: adapter,
        }
        .to_bytes(),
    )
    .unwrap();
    proxy
        .ioctl(LX_DXCLOSEADAPTER, 0x20_0500, mem.as_ref())
        .unwrap();
    proxy.close().unwrap();
    let proxy = Arc::try_unwrap(proxy)
        .ok()
        .expect("sole owner of proxy after mutator join");
    proxy.into_broker().detach().unwrap();

    let status = broker_child.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "broker child exit status: {status}");
}

/// Test 3: Live RTX 5090 zero-downtime warden upgrade
/// (`AttachStandby` -> `CommitActive` -> `Detach`) preserving the exact live
/// `/dev/dxg` descriptor and RTX 5090 adapter handle across wardens!
#[cfg(target_os = "linux")]
#[test]
fn live_rtx5090_dxg_zero_downtime_warden_upgrade() {
    if !has_live_dxg() {
        eprintln!("skipping live_rtx5090_dxg_zero_downtime_warden_upgrade: /dev/dxg absent");
        return;
    }

    let dir = TempDir::new("live-dxg-upgrade");
    let arena_base = next_test_arena_base();
    let mut broker_child = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, DXG_DEVICE_PATH);

    // 1. Warden A attaches as Active, opens `/dev/dxg`, and opens live RTX 5090 adapter.
    let transport_a = GpuioBrokerTransport::attach_active(broker_child.socket_path()).unwrap();
    let (rtx_luid, _, _) = discover_live_rtx_and_other_luid(&transport_a);
    let warden_a = DxgProxy::new(transport_a, vec![rtx_luid]);
    let live_bfd = warden_a.open().unwrap();

    let mem = AtomicGuestMemory::new(0x30_0000, 16 * 1024);
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: rtx_luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x30_0000, &open_req.to_bytes()).unwrap();
    assert_eq!(
        warden_a
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x30_0000, &mem)
            .unwrap(),
        0
    );
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x30_0000, &mut open_raw).unwrap();
    let live_adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;
    assert!(!live_adapter.is_null());

    // Baseline query on Warden A.
    let qai_req = D3dkmtQueryAdapterInfo {
        adapter: live_adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x30_1000,
        private_data_size: 4,
        _pad: 0,
    };
    mem.write_bytes(0x30_0100, &qai_req.to_bytes()).unwrap();
    assert_eq!(
        warden_a
            .ioctl(LX_DXQUERYADAPTERINFO, 0x30_0100, &mem)
            .unwrap(),
        0
    );
    let mut at_before_raw = [0u8; 4];
    mem.read_bytes(0x30_1000, &mut at_before_raw).unwrap();
    let at_before = D3dkmtAdapterType::from_bytes(&at_before_raw).unwrap();
    assert!(at_before.render_supported());

    // 2. Warden A exports live upgrade state; Warden B attaches as Standby and imports it.
    let upgrade_state = warden_a.export_upgrade_state();
    assert_eq!(upgrade_state.broker_fd, Some(live_bfd));

    let transport_b = GpuioBrokerTransport::attach_standby(broker_child.socket_path()).unwrap();
    assert_eq!(transport_b.role(), WardenRole::Standby);
    let warden_b = DxgProxy::from_upgrade_state(transport_b, upgrade_state).unwrap();

    // Standby Warden B MUST be rejected before CommitActive!
    let standby_err = warden_b
        .ioctl(LX_DXQUERYADAPTERINFO, 0x30_0100, &mem)
        .unwrap_err();
    assert!(
        matches!(
            standby_err,
            DxgError::Passthrough(PassthroughError::StandbyRoleViolation(_))
        ),
        "expected StandbyRoleViolation before CommitActive, got {standby_err:?}"
    );

    // 3. Warden B commits active (atomic epoch swap); Warden A is now demoted and rejected!
    let new_epoch = warden_b.broker().commit_active().unwrap();
    assert_eq!(new_epoch, 2);

    let demoted_err = warden_a
        .ioctl(LX_DXQUERYADAPTERINFO, 0x30_0100, &mem)
        .unwrap_err();
    assert!(
        matches!(
            demoted_err,
            DxgError::Passthrough(PassthroughError::BrokerNotActive(_))
        ),
        "expected BrokerNotActive for demoted Warden A, got {demoted_err:?}"
    );

    // Warden A detaches cleanly without closing `/dev/dxg` or disrupting Warden B.
    warden_a.into_broker().detach().unwrap();

    // 4. Warden B executes live LX_DXQUERYADAPTERINFO and LX_DXQUERYVIDEOMEMORYINFO on the
    //    EXACT SAME live RTX 5090 adapter handle opened by Warden A!
    mem.write_bytes(0x30_1000, &[0u8; 4]).unwrap();
    assert_eq!(
        warden_b
            .ioctl(LX_DXQUERYADAPTERINFO, 0x30_0100, &mem)
            .unwrap(),
        0
    );
    let mut at_after_raw = [0u8; 4];
    mem.read_bytes(0x30_1000, &mut at_after_raw).unwrap();
    let at_after = D3dkmtAdapterType::from_bytes(&at_after_raw).unwrap();
    assert_eq!(
        at_after, at_before,
        "Warden B must observe identical live RTX adapter type on surviving handle"
    );

    let qvmi_req = D3dkmtQueryVideoMemoryInfo {
        process: 0,
        adapter: live_adapter,
        memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
        ..Default::default()
    };
    mem.write_bytes(0x30_0200, &qvmi_req.to_bytes()).unwrap();
    assert_eq!(
        warden_b
            .ioctl(LX_DXQUERYVIDEOMEMORYINFO, 0x30_0200, &mem)
            .unwrap(),
        0
    );
    let mut qvmi_raw = [0u8; D3dkmtQueryVideoMemoryInfo::WIRE_LEN];
    mem.read_bytes(0x30_0200, &mut qvmi_raw).unwrap();
    let qvmi_out = D3dkmtQueryVideoMemoryInfo::from_bytes(&qvmi_raw).unwrap();
    assert!(qvmi_out.budget > 1024 * 1024 * 1024);

    // 5. Warden B closes surviving handle & `/dev/dxg`, detaches -> broker exits cleanly (status 0)!
    mem.write_bytes(
        0x30_0300,
        &D3dkmtCloseAdapter {
            adapter_handle: live_adapter,
        }
        .to_bytes(),
    )
    .unwrap();
    assert_eq!(
        warden_b.ioctl(LX_DXCLOSEADAPTER, 0x30_0300, &mem).unwrap(),
        0
    );
    warden_b.close().unwrap();
    warden_b.into_broker().detach().unwrap();

    let status = broker_child.wait_exit_within(Duration::from_secs(5));
    assert!(
        status.success(),
        "broker child did not exit cleanly after upgrade teardown: {status}"
    );
}

/// Test 4: Explicit `EOPNOTSUPP` fail-closed rejection of `current->mm`-binding
/// compute/mapping ioctls against a live `/dev/dxg` broker.
#[cfg(target_os = "linux")]
#[test]
fn live_rtx5090_dxg_mm_bound_compute_ioctls_rejected_eopnotsupp() {
    if !has_live_dxg() {
        eprintln!(
            "skipping live_rtx5090_dxg_mm_bound_compute_ioctls_rejected_eopnotsupp: /dev/dxg absent"
        );
        return;
    }

    let dir = TempDir::new("live-dxg-eopnotsupp");
    let arena_base = next_test_arena_base();
    let mut broker_child = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, DXG_DEVICE_PATH);

    let transport = GpuioBrokerTransport::attach_active(broker_child.socket_path()).unwrap();
    let (rtx_luid, _, _) = discover_live_rtx_and_other_luid(&transport);
    let proxy = DxgProxy::new(transport, vec![rtx_luid]);
    proxy.open().unwrap();

    let mem = AtomicGuestMemory::new(0x40_0000, 4096);
    let before = proxy.dispatched_ioctl_count();

    for req in [
        LX_DXCREATEALLOCATION,
        LX_DXCREATEPAGINGQUEUE,
        LX_DXCREATESYNCHRONIZATIONOBJECT,
        LX_DXLOCK2,
        LX_DXSUBMITCOMMANDTOHWQUEUE,
        LX_DXCREATEHWQUEUE,
        LX_DXCREATECONTEXTVIRTUAL,
        LX_CREATENATIVEFENCE,
    ] {
        let err = proxy.ioctl(req, 0x40_0000, &mem).unwrap_err();
        assert!(
            matches!(err, DxgError::UnsupportedMmBoundIoctl { request, .. } if request == req),
            "expected UnsupportedMmBoundIoctl for 0x{req:08x}, got {err:?}"
        );
        assert_eq!(err.errno(), Errno::EOPNOTSUPP.raw());
    }

    assert_eq!(
        proxy.dispatched_ioctl_count(),
        before,
        "mm-bound compute ioctls must fail closed BEFORE reaching the live broker"
    );

    proxy.close().unwrap();
    proxy.into_broker().detach().unwrap();
    let status = broker_child.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "broker child exit status: {status}");
}
