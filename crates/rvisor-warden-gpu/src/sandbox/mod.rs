//! A sandbox's GPU set as `rvisor-warden` is told it on its command line, and the
//! calls that connect to the sandbox's broker and install the guest device files.
//!
//! Flags (all absent: no GPUs, and the warden does nothing GPU-related):
//!
//! - `--gpu-broker <socket>`: the `rvisor-warden-gpuio` broker started for this sandbox.
//! - `--nvidia-driver <version>`: driver version of an ABI profile (`abi`), e.g. `580.196.11`.
//! - `--nvidia-gpu <spec>`, repeatable, in guest order (`nvidia0`, `nvidia1`, ...):
//!   `minor=<host minor>,id=<RM gpu id>,uuid=GPU-<uuid>,pci=<dddd:bb:ss.f>[,pci-id=<vvvv:dddd>][,vram=<bytes>][,model=<name>][,guest-uuid=GPU-<uuid>][,guest-pci=<dddd:bb:ss.f>][,mig=<gi>:<ci>[:<uuid>]][,mig-caps=<gi_cap_minor>:<ci_cap_minor>]`;
//!   at start the driver's card table must list each (minor, id, pci, and pci-id when given).
//! - `--nvidia-dev-dir <dir>`: where the broker finds the host nodes (default `/dev`).
//! - `--nvidia-driver-layer <dir>`: optional absolute directory containing host-matching
//!   NVIDIA userspace libraries and tools to validate or stage read-only into the guest.
//! - `--dxg-adapter <high:low>`, repeatable: a WSL2 `/dev/dxg` adapter LUID, hex.
//!
//! Before the guest's device files exist, the broker opens every assigned card's node (and, for
//! MIG slices with `mig-caps=`, both `/dev/nvidia-caps/nvidia-cap<N>` nodes) while verifying via
//! `fstat(2)` that each opened character device matches its expected NVIDIA `(major, minor)`.
//! The warden then checks, through the broker, the driver's card table and each RM id's UUID
//! against `uuid=`. For MIG slices with `mig-caps=`, it also verifies `MigMode::Enabled`,
//! subscribes to `AMPERE_SMC_PARTITION_REF` (`swizzId = gi`, patched `gi_cap` fd) and
//! `AMPERE_SMC_EXEC_PARTITION_REF` (`execPartitionId = ci`, patched `ci_cap` fd) — so RM
//! validates the capability descriptors and increments both the GI and CI refcounts — and
//! queries `NVC638_CTRL_CMD_GET_UUID` (matching any explicit `mig=<gi>:<ci>:<uuid>`). No warden
//! closes those pin descriptors (including the MIG subscription's `nvidiactl` fd): the broker
//! holds them until its last warden has left, so across a handover too. In the driver's open
//! kernel source, an open card node delays removal until closed, and an active GI/CI
//! subscription pins the partition refcount against destruction (read, not run on hardware for
//! driver unbind or MIG hardware; MIG slice checks await MIG hardware per #1383). This holds
//! for a sandbox this code started: a warden that takes over one started before the check
//! inherits no pin.

mod flags;
#[cfg(test)]
mod tests;

pub use flags::{GPU_FLAGS, GpuFlags, parse_luid};

use std::path::{Path, PathBuf};

use crate::driver_layer::{
    DriverLayerArch, DriverLayerConfig, DriverLayerManifest, MaterializeMode,
};
use crate::dxg::WinLuid;
use crate::nvidia::HostGpuConfig;
use crate::passthrough::CapabilityMask;

/// What a sandbox with GPUs is given.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxGpus {
    pub broker: PathBuf,
    pub devices: SandboxDevices,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SandboxDevices {
    Nvidia {
        driver: String,
        /// Without a trailing slash, so `/` is empty and paths are `{dev_dir}/<node>`.
        dev_dir: String,
        /// Optional host-matching NVIDIA userspace driver layer directory.
        driver_layer: Option<PathBuf>,
        gpus: Vec<HostGpuConfig>,
    },
    Dxg {
        adapters: Vec<WinLuid>,
    },
}

impl SandboxGpus {
    /// Returns the configured `--nvidia-driver-layer` directory, if any.
    #[must_use]
    pub fn driver_layer(&self) -> Option<&Path> {
        match &self.devices {
            SandboxDevices::Nvidia { driver_layer, .. } => driver_layer.as_deref(),
            SandboxDevices::Dxg { .. } => None,
        }
    }

    /// Discovers and validates the configured `--nvidia-driver-layer` directory
    /// against the sandbox's NVIDIA driver version and host architecture.
    ///
    /// Returns `Ok(None)` when no `--nvidia-driver-layer` was configured or for DXG.
    pub fn validate_driver_layer(&self) -> Result<Option<DriverLayerManifest>, String> {
        let SandboxDevices::Nvidia {
            driver,
            driver_layer: Some(layer_dir),
            ..
        } = &self.devices
        else {
            return Ok(None);
        };
        let arch = DriverLayerArch::host_default()
            .ok_or_else(|| "unsupported host architecture for NVIDIA driver layer".to_owned())?;
        let config = DriverLayerConfig::new(
            layer_dir,
            driver.as_str(),
            arch,
            CapabilityMask::DEFAULT_COMPUTE,
        );
        DriverLayerManifest::discover(&config)
            .map(Some)
            .map_err(|e| format!("`--nvidia-driver-layer {}`: {e}", layer_dir.display()))
    }

    /// Validates the configured `--nvidia-driver-layer` directory and materializes
    /// its files and SONAME symlinks into `dest`.
    ///
    /// Returns `Ok(None)` when no `--nvidia-driver-layer` was configured or for DXG.
    pub fn stage_driver_layer(
        &self,
        dest: &Path,
        mode: MaterializeMode,
    ) -> Result<Option<DriverLayerManifest>, String> {
        let Some(manifest) = self.validate_driver_layer()? else {
            return Ok(None);
        };
        manifest.materialize(dest, mode).map_err(|e| {
            format!(
                "cannot stage NVIDIA driver layer into {}: {e}",
                dest.display()
            )
        })?;
        Ok(Some(manifest))
    }
}

#[cfg(target_os = "linux")]
pub use install::{InstalledSandboxGpus, standin_uuid_check};

#[cfg(target_os = "linux")]
mod install {
    use std::sync::Arc;

    use rvisor_kernel_fs::{Filesystem, Vfs};
    use rvisor_kernel_table::RegisteredThread;
    use rvisor_warden_gpuio::nv_query as rm;

    use super::flags::parse_mig_or_gpu_uuid;
    use super::{SandboxDevices, SandboxGpus};
    use crate::abi::constants as c;
    use crate::abi::structs::{
        NvIoctlCardInfo, Nvc637AllocationParameters, Nvc638AllocationParameters,
        Nvc638CtrlGetUuidParams, Nvos54Parameters, Nvos64Parameters,
    };
    use crate::broker_transport::GpuioBrokerTransport;
    use crate::chardev::{
        DeviceRegistry, NvidiaDeviceFile, install_dxg_device, install_nvidia_devices,
        install_nvidia_devices_mappable,
    };
    use crate::dxg::{DXG_DEVICE_PATH, DxgProxy, probe_host_adapters};
    use crate::nvidia::{
        ActiveCudaContextSummary, GpuUuid, HostGpuConfig, MigSliceAssignment, NV_MAX_DEVICES,
        NvidiaProxy, RollbackResetReport,
    };
    use crate::passthrough::{
        BrokerFdId, BrokerTransport, CapabilityMask, FdPatch, PassthroughFd, StagedBlock,
        StagedIoctl, staged_nested_offset,
    };

    const O_RDONLY: u32 = 0;
    const O_RDWR: u32 = 2;
    const CARD_INFO_LEN: usize = NV_MAX_DEVICES * NvIoctlCardInfo::SIZE;
    const NV_ESC_CARD_INFO_IOWR: u64 =
        (3 << 30) | ((CARD_INFO_LEN as u64) << 16) | (0x46 << 8) | 0xC8;

    /// Live handle to the installed sandbox GPU proxy returned by
    /// [`SandboxGpus::install_mappable`].
    pub struct InstalledSandboxGpus {
        kind: InstalledKind,
    }

    enum InstalledKind {
        Nvidia {
            proxy: Arc<NvidiaProxy<GpuioBrokerTransport>>,
            _device_file: Arc<NvidiaDeviceFile<GpuioBrokerTransport>>,
        },
        Dxg {
            proxy: Arc<DxgProxy<GpuioBrokerTransport>>,
        },
    }

    impl InstalledSandboxGpus {
        #[cfg(test)]
        pub(super) fn from_dxg_for_test(proxy: Arc<DxgProxy<GpuioBrokerTransport>>) -> Self {
            Self {
                kind: InstalledKind::Dxg { proxy },
            }
        }

        /// Abandon the installed GPU's broker connection when tearing down a killed sandbox.
        pub fn abandon_broker(&self) {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => proxy.abandon_broker(),
                InstalledKind::Dxg { proxy } => proxy.broker().abandon_broker(),
            }
        }

        /// Returns the live NVIDIA proxy if this sandbox uses NVIDIA GPUs.
        #[must_use]
        pub fn nvidia_proxy(&self) -> Option<&Arc<NvidiaProxy<GpuioBrokerTransport>>> {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => Some(proxy),
                InstalledKind::Dxg { .. } => None,
            }
        }

        /// Returns the live DXG proxy if this sandbox uses WSL2 `/dev/dxg`.
        #[must_use]
        pub fn dxg_proxy(&self) -> Option<&Arc<DxgProxy<GpuioBrokerTransport>>> {
            match &self.kind {
                InstalledKind::Dxg { proxy } => Some(proxy),
                InstalledKind::Nvidia { .. } => None,
            }
        }

        /// Returns tracked GPU bytes (device VRAM + UVM) for spot reclaim / exposure
        /// reporting. Returns `0` for `/dev/dxg`.
        #[must_use]
        pub fn tracked_gpu_bytes(&self) -> u64 {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => proxy.tracked_gpu_bytes(),
                InstalledKind::Dxg { .. } => 0,
            }
        }

        /// Returns `true` if the sandbox currently has an active CUDA context or live
        /// GPU driver state (RM clients/contexts/objects, open `/dev/nvidia-uvm`
        /// descriptor, UVM mappings, driver-pinned extents, GPU mmap contexts, or open
        /// `/dev/dxg` device contexts).
        ///
        /// Used by `rvisor-warden` to fail closed (`409 Conflict`) when a non-GPU
        /// snapshot (`gpu=False`) is requested while CUDA/GPU contexts are active.
        #[must_use]
        pub fn has_active_cuda_context(&self) -> bool {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => proxy.has_active_cuda_context(),
                InstalledKind::Dxg { proxy } => proxy.has_active_device_context(),
            }
        }

        /// Returns a structured breakdown of active CUDA / NVIDIA driver state for
        /// NVIDIA sandboxes, or `None` for `/dev/dxg`.
        #[must_use]
        pub fn active_cuda_context_summary(&self) -> Option<ActiveCudaContextSummary> {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => Some(proxy.active_cuda_context_summary()),
                InstalledKind::Dxg { .. } => None,
            }
        }

        /// Checks whether a CPU-only (`gpu=False`) snapshot is permitted on this GPU
        /// sandbox, failing closed with a human-readable reason if an active CUDA / GPU
        /// context is present.
        pub fn check_non_gpu_snapshot_allowed(&self) -> Result<(), String> {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => {
                    let summary = proxy.active_cuda_context_summary();
                    if summary.has_active_context() {
                        Err(format!(
                            "cannot take non-GPU snapshot (gpu=false) with active CUDA context ({summary})"
                        ))
                    } else {
                        Ok(())
                    }
                }
                InstalledKind::Dxg { proxy } => {
                    if proxy.has_active_device_context() {
                        Err(
                            "cannot take non-GPU snapshot (gpu=false) with active /dev/dxg device context"
                                .into(),
                        )
                    } else {
                        Ok(())
                    }
                }
            }
        }

        /// Tears down all active GPU/CUDA driver state on the existing broker connection
        /// for an in-place rollback (`sb.rollback(snap)`), preserving assigned GPUs and
        /// the live broker transport so target GPU state or a fresh CUDA context can be
        /// restored afterwards.
        pub fn reset_for_in_place_rollback(&self) -> Result<RollbackResetReport, String> {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => proxy
                    .reset_for_in_place_rollback()
                    .map_err(|e| e.to_string()),
                InstalledKind::Dxg { proxy } => {
                    let closed_fds = proxy
                        .reset_for_in_place_rollback()
                        .map_err(|e| e.to_string())?;
                    Ok(RollbackResetReport {
                        closed_fds,
                        ..RollbackResetReport::default()
                    })
                }
            }
        }

        /// Pre-lock check for whether the sandbox's current GPU state is eligible for
        /// GPU checkpointing, returning a human-readable refusal reason if not.
        pub fn is_checkpointable(&self) -> Result<(), String> {
            match &self.kind {
                InstalledKind::Nvidia { proxy, .. } => {
                    proxy.check_checkpointable().map_err(|reasons| {
                        reasons
                            .into_iter()
                            .map(|r| r.to_string())
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                }
                InstalledKind::Dxg { .. } => {
                    Err("WSL2 /dev/dxg sandboxes are not GPU-checkpointable".into())
                }
            }
        }
    }

    /// Every flag must describe a card the driver lists: same minor, RM id, PCI address
    /// and, when given, PCI ids.
    fn check_card_table(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        gpus: &[HostGpuConfig],
    ) -> Result<(), String> {
        let mut table = vec![0u8; CARD_INFO_LEN];
        let ret = transport.ioctl(fd, NV_ESC_CARD_INFO_IOWR, 0, &mut table);
        match ret {
            Ok(0) => {}
            Ok(r) => return Err(format!("NV_ESC_CARD_INFO returned {r}")),
            Err(e) => return Err(format!("NV_ESC_CARD_INFO failed: {e}")),
        }
        let cards: Vec<NvIoctlCardInfo> = table
            .as_chunks::<{ NvIoctlCardInfo::SIZE }>()
            .0
            .iter()
            .filter_map(|c| NvIoctlCardInfo::from_bytes(c).ok())
            .filter(|c| c.valid != 0)
            .collect();
        for gpu in gpus {
            let listed = cards.iter().any(|c| {
                let p = &c.pci_info;
                c.minor_number == gpu.host_minor
                    && c.gpu_id == gpu.host_gpu_id
                    && (p.domain, p.bus, p.slot, p.function)
                        == (gpu.pci_domain, gpu.pci_bus, gpu.pci_slot, gpu.pci_function)
                    && (gpu.pci_device_id == 0
                        || (p.vendor_id, p.device_id) == (gpu.pci_vendor_id, gpu.pci_device_id))
            });
            if !listed {
                return Err(format!(
                    "the driver lists no card with minor {}, id {:#x}, pci {:04x}:{:02x}:{:02x}.{:x}{}",
                    gpu.host_minor,
                    gpu.host_gpu_id,
                    gpu.pci_domain,
                    gpu.pci_bus,
                    gpu.pci_slot,
                    gpu.pci_function,
                    if gpu.pci_device_id == 0 {
                        String::new()
                    } else {
                        format!(
                            ", pci-id {:04x}:{:04x}",
                            gpu.pci_vendor_id, gpu.pci_device_id
                        )
                    }
                ));
            }
        }
        Ok(())
    }

    fn ioctl_result(ret: Result<i32, crate::passthrough::PassthroughError>) -> Result<(), String> {
        match ret {
            Ok(0) => Ok(()),
            Ok(r) => Err(format!("ioctl returned {r}")),
            Err(e) => Err(e.to_string()),
        }
    }

    fn driver_uuid(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        gpu_id: u32,
    ) -> Result<GpuUuid, String> {
        let params = rm::encode_gpu_uuid_req(gpu_id, rm::UuidFormat::Binary);
        let primary = rm::encode_nvos54_control(
            client,
            client,
            rm::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            0,
            params.len() as u32,
        );
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_CONTROL, primary.len());
        let mut block = StagedBlock::new(primary.to_vec());
        let at = block.push(std::mem::offset_of!(Nvos54Parameters, params), &params);
        ioctl_result(transport.ioctl_block(fd, cmd, &mut block))?;
        let status = rm::decode_nvos54_status(block.bytes[..primary.len()].try_into().unwrap());
        if status != 0 {
            return Err(format!("RM_CONTROL status {status:#x}"));
        }
        let reply: &[u8; rm::GPU_UUID_PARAMS_SIZE] = block.bytes[at..].try_into().unwrap();
        rm::decode_gpu_uuid_binary(reply)
            .map(GpuUuid::from_bytes)
            .ok_or_else(|| {
                let len = u32::from_le_bytes([reply[264], reply[265], reply[266], reply[267]]);
                format!("driver UUID of {len} bytes, not 16")
            })
    }

    fn format_mig_uuid(uuid: GpuUuid) -> String {
        let s = uuid.to_string();
        if let Some(rest) = s.strip_prefix("GPU-") {
            format!("MIG-{rest}")
        } else {
            s
        }
    }

    fn rm_alloc_block(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        parent: u32,
        handle: u32,
        class: u32,
        params: &[u8],
    ) -> Result<(), String> {
        let primary =
            rm::encode_nvos64_alloc(client, parent, handle, class, 0, params.len() as u32);
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_ALLOC, primary.len());
        let mut block = StagedBlock::new(primary.to_vec());
        block.push(
            std::mem::offset_of!(Nvos64Parameters, p_alloc_parms),
            params,
        );
        ioctl_result(transport.ioctl_block(fd, cmd, &mut block))?;
        let (_, status) = rm::decode_nvos64_reply(block.bytes[..primary.len()].try_into().unwrap());
        if status != 0 {
            return Err(format!("RM_ALLOC({class:#x}) status {status:#x}"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_with_cap_fd(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        parent: u32,
        handle: u32,
        class: u32,
        nested: Vec<u8>,
        cap_descriptor_offset: usize,
        cap_fd: BrokerFdId,
    ) -> Result<(), String> {
        let primary =
            rm::encode_nvos64_alloc(client, parent, handle, class, 0, nested.len() as u32);
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_ALLOC, primary.len());
        let fd_offset = staged_nested_offset(primary.len()) + cap_descriptor_offset;
        let mut staged = StagedIoctl {
            primary: primary.to_vec(),
            nested: Some((
                std::mem::offset_of!(Nvos64Parameters, p_alloc_parms),
                nested,
            )),
            fd_patch: Some(FdPatch {
                offset: fd_offset,
                fd: cap_fd,
            }),
        };
        ioctl_result(transport.ioctl_staged(fd, cmd, &mut staged))?;
        let (_, status) = rm::decode_nvos64_reply(staged.primary.as_slice().try_into().unwrap());
        if status != 0 {
            return Err(format!("RM_ALLOC({class:#x}) status {status:#x}"));
        }
        Ok(())
    }

    fn driver_gpu_instances(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        gpu_id: u32,
    ) -> Result<(u32, u32), String> {
        let params = rm::encode_gpu_id_info_v2_req(gpu_id);
        let primary = rm::encode_nvos54_control(
            client,
            client,
            rm::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
            0,
            params.len() as u32,
        );
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_CONTROL, primary.len());
        let mut block = StagedBlock::new(primary.to_vec());
        let at = block.push(std::mem::offset_of!(Nvos54Parameters, params), &params);
        ioctl_result(transport.ioctl_block(fd, cmd, &mut block))?;
        let status = rm::decode_nvos54_status(block.bytes[..primary.len()].try_into().unwrap());
        if status != 0 {
            return Err(format!("GPU_GET_ID_INFO_V2 status {status:#x}"));
        }
        rm::decode_gpu_id_info_v2_instances(
            &block.bytes[at..at + rm::NV0000_GPU_ID_INFO_V2_SIZE],
            gpu_id,
        )
        .ok_or_else(|| format!("GPU_GET_ID_INFO_V2 did not match gpu_id {gpu_id:#x}"))
    }

    fn driver_mig_mode(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        h_subdevice: u32,
    ) -> Result<rm::MigMode, String> {
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_CONTROL, rm::NVOS54_SIZE);
        let mut last_err = String::from("NV2080_CTRL_CMD_GPU_GET_INFO_V2 failed for all sizes");
        for &params_size in &rm::GPU_INFO_V2_SIZES {
            let mut params = vec![0u8; params_size];
            rm::encode_gpu_mig_mode_req(&mut params);
            let primary = rm::encode_nvos54_control(
                client,
                h_subdevice,
                rm::NV2080_CTRL_CMD_GPU_GET_INFO_V2,
                0,
                params_size as u32,
            );
            let mut block = StagedBlock::new(primary.to_vec());
            let at = block.push(std::mem::offset_of!(Nvos54Parameters, params), &params);
            if let Err(e) = ioctl_result(transport.ioctl_block(fd, cmd, &mut block)) {
                last_err = format!("GPU_GET_INFO_V2({params_size}): {e}");
                continue;
            }
            let status = rm::decode_nvos54_status(block.bytes[..primary.len()].try_into().unwrap());
            if status != 0 {
                last_err = format!("GPU_GET_INFO_V2({params_size}) status {status:#x}");
                continue;
            }
            if let Some(mode) = rm::decode_gpu_mig_mode(&block.bytes[at..at + params_size]) {
                return Ok(mode);
            }
            last_err = format!("GPU_GET_INFO_V2({params_size}) left MIG mode unwritten");
        }
        Err(last_err)
    }

    fn driver_mig_ci_uuid(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        h_ci_ref: u32,
    ) -> Result<GpuUuid, String> {
        let params = Nvc638CtrlGetUuidParams::default().to_bytes();
        let primary = rm::encode_nvos54_control(
            client,
            h_ci_ref,
            c::NVC638_CTRL_CMD_GET_UUID,
            0,
            Nvc638CtrlGetUuidParams::SIZE as u32,
        );
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_CONTROL, primary.len());
        let mut block = StagedBlock::new(primary.to_vec());
        let at = block.push(std::mem::offset_of!(Nvos54Parameters, params), &params);
        ioctl_result(transport.ioctl_block(fd, cmd, &mut block))?;
        let status = rm::decode_nvos54_status(block.bytes[..primary.len()].try_into().unwrap());
        if status != 0 {
            return Err(format!("NVC638_CTRL_CMD_GET_UUID status {status:#x}"));
        }
        let reply = Nvc638CtrlGetUuidParams::from_bytes(
            &block.bytes[at..at + Nvc638CtrlGetUuidParams::SIZE],
        )
        .map_err(|e| format!("NVC638_CTRL_CMD_GET_UUID decode failed: {e}"))?;
        if reply.uuid == [0u8; 16] {
            return Err("NVC638_CTRL_CMD_GET_UUID returned all-zero UUID".into());
        }
        let binary = GpuUuid::from_bytes(reply.uuid);
        if reply.uuid_str.iter().any(|&b| b != 0) {
            let nul = reply.uuid_str.iter().position(|&b| b == 0).ok_or_else(|| {
                "NVC638_CTRL_CMD_GET_UUID uuidStr missing NUL terminator".to_owned()
            })?;
            let text = std::str::from_utf8(&reply.uuid_str[..nul])
                .map_err(|_| "NVC638_CTRL_CMD_GET_UUID uuidStr is not UTF-8".to_owned())?;
            let parsed = parse_mig_or_gpu_uuid(text)
                .ok_or_else(|| format!("NVC638_CTRL_CMD_GET_UUID malformed uuidStr `{text}`"))?;
            if parsed != binary {
                return Err(format!(
                    "NVC638_CTRL_CMD_GET_UUID uuidStr `{text}` disagrees with binary {}",
                    format_mig_uuid(binary)
                ));
            }
        }
        Ok(binary)
    }

    /// Subscribes `client` to the assigned MIG GI and CI using their broker-opened
    /// capability descriptors, verifying `MigMode::Enabled`, RM capability validation,
    /// and the Compute Instance UUID. Leaving `client` allocated on `fd` keeps RM's
    /// GI and CI refcounts pinned until the broker exits.
    #[allow(clippy::too_many_arguments)]
    fn check_and_pin_mig_slice(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        client: u32,
        gpu_idx: u32,
        gpu: &HostGpuConfig,
        mig: &MigSliceAssignment,
        gi_cap_fd: BrokerFdId,
        ci_cap_fd: BrokerFdId,
    ) -> Result<(), String> {
        let prefix = |why: String| {
            format!(
                "minor {} (MIG gi={} ci={}): {why}",
                gpu.host_minor, mig.gi_id, mig.ci_id
            )
        };
        let (device_instance, sub_device_instance) =
            driver_gpu_instances(transport, fd, client, gpu.host_gpu_id).map_err(prefix)?;

        let base = 0x0001_0001u32 + gpu_idx * 4;
        let (h_device, h_subdevice, h_gi_ref, h_ci_ref) = (base, base + 1, base + 2, base + 3);

        rm_alloc_block(
            transport,
            fd,
            client,
            client,
            h_device,
            rm::NV01_DEVICE_0,
            &rm::encode_nv0080_alloc_params(device_instance),
        )
        .map_err(prefix)?;
        rm_alloc_block(
            transport,
            fd,
            client,
            h_device,
            h_subdevice,
            rm::NV20_SUBDEVICE_0,
            &rm::encode_nv2080_alloc_params(sub_device_instance),
        )
        .map_err(prefix)?;

        let mode = driver_mig_mode(transport, fd, client, h_subdevice).map_err(prefix)?;
        if mode != rm::MigMode::Enabled {
            return Err(prefix(format!(
                "driver MIG mode is {mode:?}, expected Enabled"
            )));
        }

        let gi_params = Nvc637AllocationParameters {
            cap_descriptor: 0,
            swizz_id: mig.gi_id,
        }
        .to_bytes();
        rm_alloc_with_cap_fd(
            transport,
            fd,
            client,
            h_subdevice,
            h_gi_ref,
            c::AMPERE_SMC_PARTITION_REF.raw(),
            gi_params,
            std::mem::offset_of!(Nvc637AllocationParameters, cap_descriptor),
            gi_cap_fd,
        )
        .map_err(|e| {
            prefix(format!(
                "AMPERE_SMC_PARTITION_REF (cap {}): {e}",
                mig.gi_cap_minor
            ))
        })?;

        let ci_params = Nvc638AllocationParameters {
            cap_descriptor: 0,
            exec_partition_id: mig.ci_id,
        }
        .to_bytes();
        rm_alloc_with_cap_fd(
            transport,
            fd,
            client,
            h_gi_ref,
            h_ci_ref,
            c::AMPERE_SMC_EXEC_PARTITION_REF.raw(),
            ci_params,
            std::mem::offset_of!(Nvc638AllocationParameters, cap_descriptor),
            ci_cap_fd,
        )
        .map_err(|e| {
            prefix(format!(
                "AMPERE_SMC_EXEC_PARTITION_REF (cap {}): {e}",
                mig.ci_cap_minor
            ))
        })?;

        let driver_ci_uuid = driver_mig_ci_uuid(transport, fd, client, h_ci_ref).map_err(prefix)?;
        let explicit_mig_uuid = mig.mig_uuid != gpu.uuid && Some(mig.mig_uuid) != gpu.guest_uuid;
        if explicit_mig_uuid && driver_ci_uuid != mig.mig_uuid {
            return Err(prefix(format!(
                "driver MIG UUID {}, expected {}",
                format_mig_uuid(driver_ci_uuid),
                format_mig_uuid(mig.mig_uuid)
            )));
        }
        Ok(())
    }

    fn check_uuids_and_mig(
        transport: &GpuioBrokerTransport,
        fd: BrokerFdId,
        gpus: &[HostGpuConfig],
        mig_caps: &[Option<(BrokerFdId, BrokerFdId)>],
    ) -> Result<bool, String> {
        let Some(first) = gpus.first() else {
            return Ok(false);
        };
        let error = |gpu: &HostGpuConfig, why: String| {
            format!("minor {}: {why}, expected {}", gpu.host_minor, gpu.uuid)
        };
        let mut alloc = rm::encode_nvos64_alloc(0, 0, 0, rm::NV01_ROOT_CLIENT, 0, 0);
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_ALLOC, alloc.len());
        ioctl_result(transport.ioctl(fd, cmd, 0, &mut alloc)).map_err(|e| error(first, e))?;
        let (client, status) = rm::decode_nvos64_reply(&alloc);
        if status != 0 || client == 0 {
            return Err(error(
                first,
                format!("RM_ALLOC status {status:#x}, client {client:#x}"),
            ));
        }
        let mut any_mig_pinned = false;
        let checked = gpus.iter().enumerate().try_for_each(|(idx, gpu)| {
            let uuid =
                driver_uuid(transport, fd, client, gpu.host_gpu_id).map_err(|e| error(gpu, e))?;
            if uuid != gpu.uuid {
                return Err(error(gpu, format!("driver UUID {uuid}")));
            }
            if let (Some(mig), Some((gi_cap_fd, ci_cap_fd))) =
                (gpu.mig_slice.as_ref(), mig_caps[idx])
            {
                check_and_pin_mig_slice(
                    transport, fd, client, idx as u32, gpu, mig, gi_cap_fd, ci_cap_fd,
                )?;
                any_mig_pinned = true;
            }
            Ok(())
        });
        if checked.is_ok() && any_mig_pinned {
            return Ok(true);
        }
        let mut free = rm::encode_nvos00_free(client, client, client);
        let cmd = rm::linux_iowr(rm::NV_IOCTL_MAGIC, rm::NV_ESC_RM_FREE, free.len());
        let freed = ioctl_result(transport.ioctl(fd, cmd, 0, &mut free));
        checked?;
        freed.map_err(|e| error(first, e))?;
        let status = rm::decode_nvos00_status(&free);
        if status != 0 {
            return Err(error(first, format!("RM_FREE status {status:#x}")));
        }
        Ok(false)
    }

    /// Has the broker open every assigned card's node (and MIG capability nodes when
    /// `mig-caps` are present), then checks the driver's card table, each card's UUID,
    /// and each configured MIG slice's mode, capability-bound GI/CI subscriptions, and
    /// Compute Instance UUID. Nothing closes the pin descriptors (including the MIG
    /// subscription's `nvidiactl` fd): the broker holds them until its last warden has
    /// left and it shuts down.
    fn check_cards(
        transport: &GpuioBrokerTransport,
        dev_dir: &str,
        gpus: &[HostGpuConfig],
    ) -> Result<(), String> {
        let open = |path: String, flags: u32| {
            transport
                .open_device(&path, flags)
                .map_err(|e| format!("does not open {path}: {e}"))
        };
        let mut opened_pins = Vec::with_capacity(gpus.len() * 3);
        let close_pins = |pins: &[BrokerFdId]| {
            for &pin_fd in pins {
                let _ = transport.close_fd(pin_fd);
            }
        };
        let mut mig_caps = Vec::with_capacity(gpus.len());
        for gpu in gpus {
            let card_fd = match open(format!("{dev_dir}/nvidia{}", gpu.host_minor), O_RDWR) {
                Ok(fd) => fd,
                Err(e) => {
                    close_pins(&opened_pins);
                    return Err(e);
                }
            };
            opened_pins.push(card_fd);
            if let Some(mig) = &gpu.mig_slice {
                match (mig.gi_cap_minor, mig.ci_cap_minor) {
                    (0, 0) => mig_caps.push(None),
                    (0, ci) | (ci, 0) => {
                        close_pins(&opened_pins);
                        return Err(format!(
                            "minor {}: incomplete MIG capability minors (gi={}, ci={})",
                            gpu.host_minor, mig.gi_cap_minor, ci
                        ));
                    }
                    (gi_cap, ci_cap) if gi_cap == ci_cap => {
                        close_pins(&opened_pins);
                        return Err(format!(
                            "minor {}: MIG GI and CI capability minors must differ (both {gi_cap})",
                            gpu.host_minor
                        ));
                    }
                    (gi_cap, ci_cap) => {
                        let gi_fd = match open(
                            format!("{dev_dir}/nvidia-caps/nvidia-cap{gi_cap}"),
                            O_RDONLY,
                        ) {
                            Ok(fd) => fd,
                            Err(e) => {
                                close_pins(&opened_pins);
                                return Err(e);
                            }
                        };
                        opened_pins.push(gi_fd);
                        let ci_fd = match open(
                            format!("{dev_dir}/nvidia-caps/nvidia-cap{ci_cap}"),
                            O_RDONLY,
                        ) {
                            Ok(fd) => fd,
                            Err(e) => {
                                close_pins(&opened_pins);
                                return Err(e);
                            }
                        };
                        opened_pins.push(ci_fd);
                        mig_caps.push(Some((gi_fd, ci_fd)));
                    }
                }
            } else {
                mig_caps.push(None);
            }
        }
        let fd = match open(format!("{dev_dir}/nvidiactl"), O_RDWR) {
            Ok(fd) => fd,
            Err(e) => {
                close_pins(&opened_pins);
                return Err(e);
            }
        };
        let checked = check_card_table(transport, fd, gpus)
            .and_then(|()| check_uuids_and_mig(transport, fd, gpus, &mig_caps));
        match checked {
            Ok(true) => Ok(()),
            Ok(false) => {
                let _ = transport.close_fd(fd);
                Ok(())
            }
            Err(e) => {
                let _ = transport.close_fd(fd);
                close_pins(&opened_pins);
                Err(e)
            }
        }
    }

    /// What a stand-in driver answers to the root-client calls of [`SandboxGpus::install`],
    /// for tests whose broker runs a function in place of `ioctl(2)`: the allocation, the
    /// UUID of `gpu_id` (`uuid` as the flag spells it) asked by that client, and its free.
    /// Any other request is `ENOTTY`. The order of the calls is not checked.
    pub fn standin_uuid_check(
        request: u64,
        block: &mut [u8],
        gpu_id: u32,
        uuid: &str,
    ) -> Result<i32, i32> {
        const ENOTTY: i32 = 25;
        const CLIENT: u32 = 1;
        let iowr = |nr, size| rm::linux_iowr(rm::NV_IOCTL_MAGIC, nr, size);
        let at = rm::NVOS54_SIZE.next_multiple_of(64);
        let control = rm::encode_nvos54_control(
            CLIENT,
            CLIENT,
            rm::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            0,
            rm::GPU_UUID_PARAMS_SIZE as u32,
        );
        if request == iowr(rm::NV_ESC_RM_ALLOC, rm::NVOS64_SIZE)
            && block[..] == rm::encode_nvos64_alloc(0, 0, 0, rm::NV01_ROOT_CLIENT, 0, 0)
        {
            block[8..12].copy_from_slice(&CLIENT.to_le_bytes());
        } else if request == iowr(rm::NV_ESC_RM_CONTROL, rm::NVOS54_SIZE)
            && block.len() == at + rm::GPU_UUID_PARAMS_SIZE
            && block[..16] == control[..16]
            && block[16..24] != [0; 8]
            && block[24..rm::NVOS54_SIZE] == control[24..]
            && block[at..] == rm::encode_gpu_uuid_req(gpu_id, rm::UuidFormat::Binary)
        {
            let uuid = crate::inventory::parse_gpu_uuid(uuid).ok_or(ENOTTY)?;
            block[at + 8..at + 24].copy_from_slice(uuid.as_bytes());
            block[at + 264..].copy_from_slice(&16u32.to_le_bytes());
        } else if request != iowr(rm::NV_ESC_RM_FREE, rm::NVOS00_SIZE)
            || block[..] != rm::encode_nvos00_free(CLIENT, CLIENT, CLIENT)
        {
            return Err(ENOTTY);
        }
        Ok(0)
    }

    impl SandboxGpus {
        /// Attach to the broker as the active warden, check that it opens every assigned
        /// node (or holds every assigned `/dev/dxg` adapter), then create the device files in
        /// `dev`. Any failure leaves no device file the guest could see.
        pub fn install(
            &self,
            vfs: &Vfs,
            thread: &RegisteredThread,
            dev: &Filesystem,
        ) -> Result<(), String> {
            self.install_inner(vfs, thread, dev, None).map(|_| ())
        }

        /// Like [`Self::install`], but enables guest `mmap()` on NVIDIA device nodes via
        /// `registry` and returns an [`InstalledSandboxGpus`] handle to the live proxy.
        /// Any failure leaves no device file the guest could see.
        pub fn install_mappable(
            &self,
            vfs: &Vfs,
            thread: &RegisteredThread,
            dev: &Filesystem,
            registry: Arc<dyn DeviceRegistry>,
        ) -> Result<InstalledSandboxGpus, String> {
            self.install_inner(vfs, thread, dev, Some(registry))
        }

        fn install_inner(
            &self,
            vfs: &Vfs,
            thread: &RegisteredThread,
            dev: &Filesystem,
            registry: Option<Arc<dyn DeviceRegistry>>,
        ) -> Result<InstalledSandboxGpus, String> {
            let broker = self.broker.display();
            let transport = GpuioBrokerTransport::attach_active(&self.broker)
                .map_err(|e| format!("cannot attach to GPU broker {broker}: {e}"))?;
            match &self.devices {
                SandboxDevices::Nvidia {
                    driver,
                    dev_dir,
                    gpus,
                    ..
                } => {
                    check_cards(&transport, dev_dir, gpus)
                        .map_err(|e| format!("GPU broker {broker}: {e}"))?;
                    let has_verified_mig_caps = gpus.iter().any(|g| {
                        g.mig_slice
                            .as_ref()
                            .is_some_and(|m| m.gi_cap_minor != 0 && m.ci_cap_minor != 0)
                    });
                    let capabilities = if has_verified_mig_caps {
                        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG)
                    } else {
                        CapabilityMask::DEFAULT_COMPUTE
                    };
                    let proxy = NvidiaProxy::with_driver_version_str(
                        transport,
                        gpus.clone(),
                        capabilities,
                        driver,
                        false,
                    )
                    .map_err(|e| format!("NVIDIA driver {driver}: {e}"))?
                    .with_dev_dir(dev_dir.as_str());
                    let probe = |what: String, opened: Result<PassthroughFd, _>| {
                        let fd = opened.map_err(|e| {
                            format!("GPU broker {broker} does not open {what}: {e}")
                        })?;
                        proxy
                            .close_fd(fd.guest_fd)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    };
                    probe(format!("{dev_dir}/nvidiactl"), proxy.open_ctl(O_RDWR))?;
                    probe(format!("{dev_dir}/nvidia-uvm"), proxy.open_uvm(O_RDWR))?;
                    for gpu in proxy.assigned_gpus() {
                        let what = format!("{dev_dir}/nvidia{}", gpu.host_minor);
                        probe(what, proxy.open_gpu(gpu.virtual_index, O_RDWR))?;
                        if let Some(mig) = &gpu.mig_slice
                            && mig.gi_cap_minor != 0
                            && mig.ci_cap_minor != 0
                        {
                            for cap_minor in [mig.gi_cap_minor, mig.ci_cap_minor] {
                                let what = format!("{dev_dir}/nvidia-caps/nvidia-cap{cap_minor}");
                                probe(what, proxy.open_mig_cap(cap_minor, O_RDONLY))?;
                            }
                        }
                    }
                    let proxy = Arc::new(proxy);
                    let device_file = match registry {
                        Some(registry) => install_nvidia_devices_mappable(
                            vfs,
                            thread,
                            dev,
                            Arc::clone(&proxy),
                            registry,
                        ),
                        None => install_nvidia_devices(vfs, thread, dev, Arc::clone(&proxy)),
                    }
                    .map_err(|e| format!("cannot create NVIDIA device files: {e:?}"))?;
                    Ok(InstalledSandboxGpus {
                        kind: InstalledKind::Nvidia {
                            proxy,
                            _device_file: device_file,
                        },
                    })
                }
                SandboxDevices::Dxg { adapters } => {
                    let fd = transport
                        .open_device(DXG_DEVICE_PATH, O_RDWR)
                        .map_err(|e| format!("GPU broker {broker} does not open /dev/dxg: {e}"))?;
                    let host = probe_host_adapters(&transport, fd);
                    let _ = transport.close_fd(fd);
                    let host = host.map_err(|e| format!("cannot list /dev/dxg adapters: {e}"))?;
                    if let Some(missing) = adapters
                        .iter()
                        .find(|want| !host.iter().any(|h| h.luid == **want))
                    {
                        return Err(format!(
                            "/dev/dxg adapter {:08x}:{:08x} is not on this host",
                            missing.b, missing.a
                        ));
                    }
                    let proxy = Arc::new(DxgProxy::new(transport, adapters.clone()));
                    install_dxg_device(vfs, thread, dev, Arc::clone(&proxy))
                        .map_err(|e| format!("cannot create /dev/dxg: {e:?}"))?;
                    Ok(InstalledSandboxGpus {
                        kind: InstalledKind::Dxg { proxy },
                    })
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
/// Live handle to the installed sandbox GPU proxy (stub on non-Linux hosts).
pub struct InstalledSandboxGpus {
    _private: (),
}

#[cfg(not(target_os = "linux"))]
impl InstalledSandboxGpus {
    /// The broker runs on Linux only.
    pub fn abandon_broker(&self) {}

    /// Returns tracked GPU bytes (`0` on non-Linux hosts).
    #[must_use]
    pub fn tracked_gpu_bytes(&self) -> u64 {
        0
    }

    /// Pre-lock checkpointability check (stub on non-Linux hosts).
    pub fn is_checkpointable(&self) -> Result<(), String> {
        Err("GPU sandboxes need a Linux host".into())
    }
}

#[cfg(not(target_os = "linux"))]
impl SandboxGpus {
    /// The broker runs on Linux only.
    pub fn install(
        &self,
        _vfs: &rvisor_kernel_fs::Vfs,
        _thread: &rvisor_kernel_table::RegisteredThread,
        _dev: &rvisor_kernel_fs::Filesystem,
    ) -> Result<(), String> {
        Err("GPU sandboxes need a Linux host".into())
    }

    /// The broker runs on Linux only.
    pub fn install_mappable(
        &self,
        _vfs: &rvisor_kernel_fs::Vfs,
        _thread: &rvisor_kernel_table::RegisteredThread,
        _dev: &rvisor_kernel_fs::Filesystem,
        _registry: std::sync::Arc<dyn crate::chardev::DeviceRegistry>,
    ) -> Result<InstalledSandboxGpus, String> {
        Err("GPU sandboxes need a Linux host".into())
    }
}
