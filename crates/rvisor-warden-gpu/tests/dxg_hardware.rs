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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::{AbiError, ClassId, DriverVersion, constants as nv_abi_const};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{
    D3DKMT_ADAPTERS_MAX, D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY,
    D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY, D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
    D3dkmtAdapterInfo, D3dkmtAdapterType, D3dkmtCloseAdapter, D3dkmtCreateDevice,
    D3dkmtDestroyDevice, D3dkmtEnumAdapters3, D3dkmtEscape, D3dkmtHandle, D3dkmtIsFeatureEnabled,
    D3dkmtOpenAdapterFromLuid, D3dkmtQueryAdapterInfo, D3dkmtQueryVideoMemoryInfo, DXG_DEVICE_PATH,
    DXGK_FEATURE_HWSCH, DxgError, DxgProxy, DxgUpgradeState, ERRNO_EACCES, ERRNO_EOPNOTSUPP,
    KMTQAITYPE_ADAPTERTYPE, KMTQAITYPE_DRIVERVERSION, LX_CREATENATIVEFENCE, LX_DXCLOSEADAPTER,
    LX_DXCREATEALLOCATION, LX_DXCREATECONTEXTVIRTUAL, LX_DXCREATEDEVICE, LX_DXCREATEHWQUEUE,
    LX_DXCREATEPAGINGQUEUE, LX_DXCREATESYNCHRONIZATIONOBJECT, LX_DXDESTROYDEVICE,
    LX_DXENUMADAPTERS3, LX_DXESCAPE, LX_DXLOCK2, LX_DXOPENADAPTERFROMLUID, LX_DXQUERYADAPTERINFO,
    LX_DXQUERYVIDEOMEMORYINFO, LX_DXSUBMITCOMMANDTOHWQUEUE, LX_ISFEATUREENABLED,
    MAX_DXG_NESTED_BYTES, WinLuid, probe_host_adapters,
};
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, IoctlCaller, MockNvidiaBroker, NV_ESC_CARD_INFO, NV_ESC_RM_ALLOC,
    NV_ESC_RM_CONTROL, NvRmAllocParams, NvRmControlHeader, NvidiaProxy,
};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerTransport, CapabilityMask, GuestMemory, PassthroughError,
    TransientMapId, TransientMapping,
};
use rvisor_warden_gpuio::WardenRole;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);
static ARENA_SLOT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Allocates a unique page-aligned fixed arena base VA per test so parallel tests
/// in the same process never collide on `MAP_FIXED_NOREPLACE`.
fn next_test_arena_base() -> u64 {
    let slot = ARENA_SLOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    0x0000_3600_0000_0000 + slot * 0x1000_0000 // 256 MiB stride
}

/// Fresh unique temporary directory cleaned up automatically on drop.
struct TempDir {
    path: PathBuf,
}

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

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Subprocess entrypoint executing the real `rvisor-warden-gpuio` broker CLI
/// inside a separate OS process (distinct PID/TGID and address space).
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
struct BrokerChild {
    child: Option<Child>,
    socket_path: PathBuf,
}

impl BrokerChild {
    fn spawn(dir: &TempDir, arena_base: u64, arena_size: usize, allow_prefix: &str) -> Self {
        let socket_path = dir.join("gpuio.sock");
        let exe = std::env::current_exe().expect("locate current test executable");

        let mut child = Command::new(exe)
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

        let stdout = child.stdout.take().expect("piped stdout");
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

        Self {
            child: Some(child),
            socket_path,
        }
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
    assert_eq!(err.errno(), ERRNO_EACCES);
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
        assert_eq!(err.errno(), ERRNO_EOPNOTSUPP);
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

    // Frontend `NV_ESC_CARD_INFO` succeeds with ABI-wired proxy (1024 <= 2304 B).
    proxy_620
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0x50_3000,
            1024,
            &mem,
        )
        .unwrap();
}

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

fn has_live_dxg() -> bool {
    Path::new(DXG_DEVICE_PATH).exists()
}

/// Discovers all host `/dev/dxg` adapters via a live broker, returning
/// `(primary_discrete_or_best_luid, optional_unassigned_other_luid, total_host_count)`.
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
        assert_eq!(err.errno(), ERRNO_EACCES);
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
        assert_eq!(err.errno(), ERRNO_EOPNOTSUPP);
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
