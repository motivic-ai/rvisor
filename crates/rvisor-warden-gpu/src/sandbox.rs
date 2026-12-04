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

use std::path::{Path, PathBuf};

use crate::abi::{DriverAbi, DriverVersion};
use crate::driver_layer::{
    DriverLayerArch, DriverLayerConfig, DriverLayerManifest, MaterializeMode,
};
use crate::dxg::WinLuid;
use crate::inventory::parse_gpu_uuid;
use crate::nvidia::{GpuUuid, HostGpuConfig, MigSliceAssignment, NV_MAX_DEVICES, PciLocation};
use crate::passthrough::CapabilityMask;

/// The GPU flags `rvisor-warden` accepts.
pub const GPU_FLAGS: [&str; 6] = [
    "--gpu-broker",
    "--nvidia-driver",
    "--nvidia-gpu",
    "--nvidia-dev-dir",
    "--nvidia-driver-layer",
    "--dxg-adapter",
];

/// The GPU flags as given, before [`Self::resolve`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuFlags {
    broker: Option<String>,
    nvidia_driver: Option<String>,
    nvidia_dev_dir: Option<String>,
    nvidia_driver_layer: Option<String>,
    nvidia_gpus: Vec<String>,
    dxg_adapters: Vec<String>,
}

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

impl GpuFlags {
    /// Record `flag value`; `flag` must be one of [`GPU_FLAGS`].
    pub fn set(&mut self, flag: &str, value: String) -> Result<(), String> {
        if value.is_empty() {
            return Err(format!("`{flag}` needs a value"));
        }
        let slot = match flag {
            "--gpu-broker" => &mut self.broker,
            "--nvidia-driver" => &mut self.nvidia_driver,
            "--nvidia-dev-dir" => &mut self.nvidia_dev_dir,
            "--nvidia-driver-layer" => &mut self.nvidia_driver_layer,
            "--nvidia-gpu" => {
                self.nvidia_gpus.push(value);
                return Ok(());
            }
            "--dxg-adapter" => {
                self.dxg_adapters.push(value);
                return Ok(());
            }
            _ => return Err(format!("`{flag}` is not a GPU flag")),
        };
        if slot.replace(value).is_some() {
            return Err(format!("duplicate flag `{flag}`"));
        }
        Ok(())
    }

    /// Check the flags and build the sandbox's GPU set; `None` when no GPU flag was given.
    pub fn resolve(self) -> Result<Option<SandboxGpus>, String> {
        let nvidia = self.nvidia_driver.is_some()
            || self.nvidia_dev_dir.is_some()
            || self.nvidia_driver_layer.is_some()
            || !self.nvidia_gpus.is_empty();
        let dxg = !self.dxg_adapters.is_empty();
        let Some(broker) = self.broker else {
            if nvidia || dxg {
                return Err("GPU flags need `--gpu-broker <socket>`".into());
            }
            return Ok(None);
        };
        let devices = match (nvidia, dxg) {
            (false, false) => {
                return Err("`--gpu-broker` needs `--nvidia-gpu` or `--dxg-adapter`".into());
            }
            (true, true) => return Err("a sandbox gets NVIDIA GPUs or /dev/dxg, not both".into()),
            (true, false) => nvidia_devices(
                self.nvidia_driver,
                self.nvidia_dev_dir,
                self.nvidia_driver_layer,
                &self.nvidia_gpus,
            )?,
            (false, true) => {
                let adapters: Vec<WinLuid> = self
                    .dxg_adapters
                    .iter()
                    .map(|s| parse_luid(s))
                    .collect::<Result<_, _>>()?;
                if let Some(i) = (1..adapters.len()).find(|&i| adapters[..i].contains(&adapters[i]))
                {
                    return Err(format!(
                        "`--dxg-adapter {}` given twice",
                        self.dxg_adapters[i]
                    ));
                }
                SandboxDevices::Dxg { adapters }
            }
        };
        Ok(Some(SandboxGpus {
            broker: PathBuf::from(broker),
            devices,
        }))
    }
}

fn nvidia_devices(
    driver: Option<String>,
    dev_dir: Option<String>,
    driver_layer: Option<String>,
    specs: &[String],
) -> Result<SandboxDevices, String> {
    let driver = driver.ok_or("`--nvidia-gpu` needs `--nvidia-driver <version>`")?;
    let version = DriverVersion::parse(&driver).map_err(|e| format!("`--nvidia-driver`: {e}"))?;
    DriverAbi::for_version(version, false).map_err(|e| format!("`--nvidia-driver`: {e}"))?;
    if specs.is_empty() {
        return Err("`--nvidia-driver` needs at least one `--nvidia-gpu`".into());
    }
    if specs.len() > NV_MAX_DEVICES {
        return Err(format!("at most {NV_MAX_DEVICES} `--nvidia-gpu` flags"));
    }
    let dev_dir = dev_dir.unwrap_or_else(|| "/dev".into());
    if !dev_dir.starts_with('/') {
        return Err("`--nvidia-dev-dir` must be absolute".into());
    }
    let driver_layer = match driver_layer {
        Some(dir) => {
            if !dir.starts_with('/') {
                return Err("`--nvidia-driver-layer` must be absolute".into());
            }
            let trimmed = dir.trim_end_matches('/');
            Some(PathBuf::from(if trimmed.is_empty() {
                "/"
            } else {
                trimmed
            }))
        }
        None => None,
    };
    let gpus: Vec<HostGpuConfig> = specs
        .iter()
        .map(|s| parse_nvidia_gpu(s, &driver).map_err(|e| format!("`--nvidia-gpu {s}`: {e}")))
        .collect::<Result<_, _>>()?;
    for (i, gpu) in gpus.iter().enumerate() {
        let twice = |what: &str| Err(format!("`--nvidia-gpu`: {what} given twice"));
        let earlier = &gpus[..i];
        if earlier.iter().any(|g| g.host_minor == gpu.host_minor) {
            return twice(&format!("minor {}", gpu.host_minor));
        }
        if earlier.iter().any(|g| g.host_gpu_id == gpu.host_gpu_id) {
            return twice(&format!("id {:#x}", gpu.host_gpu_id));
        }
        if earlier.iter().any(|g| g.uuid == gpu.uuid) {
            return twice("a uuid");
        }
        if let Some(gu) = gpu.guest_uuid
            && earlier.iter().any(|g| g.guest_uuid == Some(gu))
        {
            return twice("a guest-uuid");
        }
        let visible_uuid = |g: &HostGpuConfig| {
            g.mig_slice
                .as_ref()
                .map_or_else(|| g.guest_uuid.unwrap_or(g.uuid), |m| m.mig_uuid)
        };
        let this_visible = visible_uuid(gpu);
        if earlier.iter().any(|g| visible_uuid(g) == this_visible) {
            return Err("`--nvidia-gpu`: guest-visible UUID collides with another GPU".into());
        }
        if let Some(gp) = gpu.guest_pci
            && earlier.iter().any(|g| g.guest_pci == Some(gp))
        {
            return twice("a guest-pci");
        }
        if let Some(mig) = &gpu.mig_slice
            && (mig.gi_cap_minor != 0 || mig.ci_cap_minor != 0)
        {
            for cap in [mig.gi_cap_minor, mig.ci_cap_minor] {
                let reused = earlier.iter().any(|g| {
                    g.mig_slice.as_ref().is_some_and(|m| {
                        (m.gi_cap_minor != 0 && m.gi_cap_minor == cap)
                            || (m.ci_cap_minor != 0 && m.ci_cap_minor == cap)
                    })
                });
                if reused {
                    return twice(&format!("mig-cap minor {cap}"));
                }
            }
        }
    }
    Ok(SandboxDevices::Nvidia {
        driver,
        dev_dir: dev_dir.trim_end_matches('/').to_owned(),
        driver_layer,
        gpus,
    })
}

fn parse_nvidia_gpu(spec: &str, driver: &str) -> Result<HostGpuConfig, String> {
    let mut gpu = HostGpuConfig {
        host_minor: u32::MAX,
        host_gpu_id: 0,
        pci_domain: 0,
        pci_bus: 0,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0,
        model_name: String::new(),
        driver_version: driver.to_owned(),
        uuid: GpuUuid([0; 16]),
        total_vram_bytes: 0,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    };
    let mut mig: Option<(u32, u32, Option<GpuUuid>)> = None;
    let mut mig_caps: Option<(u32, u32)> = None;
    let mut seen: Vec<&str> = Vec::new();
    for field in spec.split(',') {
        let (key, val) = field
            .split_once('=')
            .ok_or_else(|| format!("`{field}` is not key=value"))?;
        if seen.contains(&key) {
            return Err(format!("key `{key}` given twice"));
        }
        seen.push(key);
        let bad = || format!("bad {key} `{val}`");
        match key {
            "minor" => gpu.host_minor = val.parse().map_err(|_| bad())?,
            "id" => gpu.host_gpu_id = parse_u32(val).ok_or_else(bad)?,
            "uuid" => gpu.uuid = parse_gpu_uuid(val).ok_or_else(bad)?,
            "pci" => {
                (gpu.pci_domain, gpu.pci_bus, gpu.pci_slot, gpu.pci_function) =
                    parse_pci(val).ok_or_else(bad)?;
            }
            "pci-id" => {
                let (v, d) = val.split_once(':').ok_or_else(bad)?;
                gpu.pci_vendor_id = u16::from_str_radix(v, 16).map_err(|_| bad())?;
                gpu.pci_device_id = u16::from_str_radix(d, 16).map_err(|_| bad())?;
                if gpu.pci_device_id == 0 {
                    return Err(bad());
                }
            }
            "vram" => gpu.total_vram_bytes = val.parse().map_err(|_| bad())?,
            "model" => gpu.model_name = val.to_owned(),
            "guest-uuid" => gpu.guest_uuid = Some(parse_gpu_uuid(val).ok_or_else(bad)?),
            "guest-pci" => {
                let (domain, bus, slot, function) = parse_pci(val).ok_or_else(bad)?;
                gpu.guest_pci = Some(PciLocation {
                    domain,
                    bus,
                    slot,
                    function,
                });
            }
            "mig" => mig = Some(parse_mig(val).ok_or_else(bad)?),
            "mig-caps" => mig_caps = Some(parse_mig_caps(val).ok_or_else(bad)?),
            _ => return Err(format!("unknown key `{key}`")),
        }
    }
    let required = ["minor", "id", "uuid", "pci"];
    if gpu.host_minor >= 255 || !required.iter().all(|k| seen.contains(k)) {
        return Err("needs minor=<0..254>, id=<gpu id>, uuid=GPU-<uuid> and pci=<address>".into());
    }
    if mig_caps.is_some() && mig.is_none() {
        return Err("`mig-caps` requires `mig`".into());
    }
    if let Some((gi_id, ci_id, mig_uuid)) = mig {
        let (gi_cap_minor, ci_cap_minor) = mig_caps.unwrap_or((0, 0));
        gpu.mig_slice = Some(MigSliceAssignment {
            gi_id,
            ci_id,
            gi_cap_minor,
            ci_cap_minor,
            slice_profile: String::new(),
            mig_uuid: mig_uuid.unwrap_or_else(|| gpu.guest_uuid.unwrap_or(gpu.uuid)),
            memory_bytes: gpu.total_vram_bytes,
        });
    }
    Ok(gpu)
}

fn parse_mig_caps(s: &str) -> Option<(u32, u32)> {
    let (gi_raw, ci_raw) = s.split_once(':')?;
    if ci_raw.contains(':') {
        return None;
    }
    let gi = parse_strict_pos_u32(gi_raw)?;
    let ci = parse_strict_pos_u32(ci_raw)?;
    (gi != ci).then_some((gi, ci))
}

fn parse_strict_pos_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || s.starts_with('0') {
        return None;
    }
    let n: u32 = s.parse().ok()?;
    (n > 0).then_some(n)
}

fn parse_mig(s: &str) -> Option<(u32, u32, Option<GpuUuid>)> {
    let mut parts = s.split(':');
    let gi: u32 = parts.next()?.parse().ok()?;
    let ci: u32 = parts.next()?.parse().ok()?;
    let uuid = match parts.next() {
        None => None,
        Some(raw) => Some(parse_mig_or_gpu_uuid(raw)?),
    };
    if parts.next().is_some() {
        return None;
    }
    Some((gi, ci, uuid))
}

fn parse_mig_or_gpu_uuid(s: &str) -> Option<GpuUuid> {
    if s.starts_with("GPU-") {
        parse_gpu_uuid(s)
    } else if let Some(rest) = s.strip_prefix("MIG-") {
        parse_gpu_uuid(&format!("GPU-{rest}"))
    } else {
        None
    }
}

fn parse_u32(s: &str) -> Option<u32> {
    match s.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

fn parse_pci(s: &str) -> Option<(u32, u8, u8, u8)> {
    let (domain, rest) = s.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (slot, function) = rest.split_once('.')?;
    Some((
        u32::from_str_radix(domain, 16).ok()?,
        u8::from_str_radix(bus, 16).ok()?,
        u8::from_str_radix(slot, 16).ok()?,
        u8::from_str_radix(function, 16).ok()?,
    ))
}

/// Parse a LUID written `<high>:<low>` in hex.
pub fn parse_luid(s: &str) -> Result<WinLuid, String> {
    let bad = || format!("`--dxg-adapter {s}`: expected <high>:<low> in hex");
    let (high, low) = s.split_once(':').ok_or_else(bad)?;
    let b = u32::from_str_radix(high, 16).map_err(|_| bad())?;
    let a = u32::from_str_radix(low, 16).map_err(|_| bad())?;
    Ok(WinLuid::new(a, b))
}

#[cfg(target_os = "linux")]
pub use install::{InstalledSandboxGpus, standin_uuid_check};

#[cfg(target_os = "linux")]
mod install {
    use std::sync::Arc;

    use rvisor_kernel_fs::{Filesystem, Vfs};
    use rvisor_kernel_table::RegisteredThread;
    use rvisor_warden_gpuio::nv_query as rm;

    use super::{SandboxDevices, SandboxGpus, parse_mig_or_gpu_uuid};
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
    use crate::nvidia::{GpuUuid, HostGpuConfig, MigSliceAssignment, NV_MAX_DEVICES, NvidiaProxy};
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

    #[test]
    fn abandon_closes_installed_dxg_connection() {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        use rvisor_warden_gpuio::{BrokerConfig, BrokerError, BrokerServer};

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-dxg-abandon-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let dir = TempDir(path);
        let socket = dir.0.join("broker.sock");
        let server = BrokerServer::bind(BrokerConfig::new(&socket)).unwrap();
        let shutdown = server.shutdown_handle();
        let broker = thread::spawn(move || server.run());
        let replies = GpuioBrokerTransport::attach_active(&socket).map(|transport| {
            let installed = InstalledSandboxGpus {
                kind: InstalledKind::Dxg {
                    proxy: Arc::new(DxgProxy::new(transport, vec![])),
                },
            };
            let client = installed.dxg_proxy().unwrap().broker().client();
            let before = client.ping(1);
            installed.abandon_broker();
            (before, client.ping(2))
        });
        shutdown.shutdown();
        broker.join().unwrap().unwrap();
        assert_eq!(replies.unwrap(), (Ok(1), Err(BrokerError::Closed)));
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> Result<Option<SandboxGpus>, String> {
        let mut f = GpuFlags::default();
        for (k, v) in pairs {
            f.set(k, (*v).to_owned())?;
        }
        f.resolve()
    }

    const UUID: &str = "GPU-01020304-0506-0708-090a-0b0c0d0e0f10";
    const UUID2: &str = "GPU-11121314-1516-1718-191a-1b1c1d1e1f20";
    const GUEST_UUID: &str = "GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0";
    const GUEST_UUID2: &str = "GPU-b1b2b3b4-b5b6-b7b8-b9ba-bbbcbdbebfc0";
    const MIG_UUID: &str = "MIG-c1c2c3c4-c5c6-c7c8-c9ca-cbcccdcecfd0";

    #[test]
    fn no_gpu_flags_means_no_gpus() {
        assert_eq!(flags(&[]), Ok(None));
    }

    #[test]
    fn nvidia_gpu_spec_parses_every_field() {
        let spec = format!(
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:2b85,vram=34359738368,model=RTX"
        );
        let got = flags(&[
            ("--gpu-broker", "/run/b.sock"),
            ("--nvidia-driver", "580.196.11"),
            ("--nvidia-gpu", &spec),
            ("--nvidia-dev-dir", "/host/dev/"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(got.driver_layer(), None);
        let SandboxDevices::Nvidia {
            driver,
            dev_dir,
            driver_layer,
            gpus,
        } = got.devices
        else {
            panic!("expected NVIDIA devices");
        };
        assert_eq!(
            (driver.as_str(), dev_dir.as_str(), driver_layer),
            ("580.196.11", "/host/dev", None)
        );
        let g = &gpus[0];
        assert_eq!((g.host_minor, g.host_gpu_id, g.pci_bus), (3, 0x300, 3));
        assert_eq!((g.pci_vendor_id, g.pci_device_id), (0x10DE, 0x2B85));
        assert_eq!(g.uuid.0[0], 1);
        assert_eq!(
            (g.total_vram_bytes, g.model_name.as_str()),
            (32 << 30, "RTX")
        );
        assert_eq!(g.guest_uuid, None);
        assert_eq!(g.guest_pci, None);
        assert_eq!(g.mig_slice, None);
    }

    #[test]
    fn nvidia_gpu_spec_parses_guest_uuid_guest_pci_mig_and_driver_layer() {
        let spec0 = format!(
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,vram=10737418240,guest-uuid={GUEST_UUID},guest-pci=0000:00:01.0,mig=1:2"
        );
        let spec1 = format!(
            "minor=4,id=0x400,uuid={UUID2},pci=0000:04:00.0,guest-uuid={GUEST_UUID2},guest-pci=0000:00:02.1,mig=3:0:{MIG_UUID},mig-caps=21:22"
        );
        let got = flags(&[
            ("--gpu-broker", "/run/b.sock"),
            ("--nvidia-driver", "580.196.11"),
            ("--nvidia-driver-layer", "/var/lib/rvisor/driver-layer/"),
            ("--nvidia-gpu", &spec0),
            ("--nvidia-gpu", &spec1),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            got.driver_layer(),
            Some(Path::new("/var/lib/rvisor/driver-layer"))
        );
        let SandboxDevices::Nvidia {
            driver_layer, gpus, ..
        } = got.devices
        else {
            panic!("expected NVIDIA devices");
        };
        assert_eq!(
            driver_layer,
            Some(PathBuf::from("/var/lib/rvisor/driver-layer"))
        );
        assert_eq!(gpus.len(), 2);

        let g0 = &gpus[0];
        assert_eq!(g0.guest_uuid, parse_gpu_uuid(GUEST_UUID));
        assert_eq!(
            g0.guest_pci,
            Some(PciLocation {
                domain: 0,
                bus: 0,
                slot: 1,
                function: 0,
            })
        );
        let m0 = g0.mig_slice.as_ref().expect("mig slice 0");
        assert_eq!((m0.gi_id, m0.ci_id), (1, 2));
        assert_eq!((m0.gi_cap_minor, m0.ci_cap_minor), (0, 0));
        assert_eq!(m0.mig_uuid, parse_gpu_uuid(GUEST_UUID).unwrap());
        assert_eq!(m0.memory_bytes, 10 << 30);

        let g1 = &gpus[1];
        assert_eq!(g1.guest_uuid, parse_gpu_uuid(GUEST_UUID2));
        assert_eq!(
            g1.guest_pci,
            Some(PciLocation {
                domain: 0,
                bus: 0,
                slot: 2,
                function: 1,
            })
        );
        let m1 = g1.mig_slice.as_ref().expect("mig slice 1");
        assert_eq!((m1.gi_id, m1.ci_id), (3, 0));
        assert_eq!((m1.gi_cap_minor, m1.ci_cap_minor), (21, 22));
        assert_eq!(m1.mig_uuid.0[0], 0xc1);
    }

    #[test]
    fn driver_layer_root_path_is_preserved() {
        let spec = format!("minor=0,id=1,uuid={UUID},pci=0000:01:00.0");
        let got = flags(&[
            ("--gpu-broker", "/b"),
            ("--nvidia-driver", "580.196.11"),
            ("--nvidia-driver-layer", "/"),
            ("--nvidia-gpu", &spec),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(got.driver_layer(), Some(Path::new("/")));
    }

    #[test]
    fn dxg_adapter_parses_high_then_low() {
        let got = flags(&[("--gpu-broker", "/b"), ("--dxg-adapter", "1:abc")])
            .unwrap()
            .unwrap();
        assert_eq!(got.driver_layer(), None);
        assert_eq!(
            got.devices,
            SandboxDevices::Dxg {
                adapters: vec![WinLuid::new(0xABC, 1)]
            }
        );
    }

    #[test]
    fn inconsistent_gpu_flags_are_refused() {
        let gpu = |minor: u32, id: u32, uuid_tail: u8| {
            format!(
                "minor={minor},id={id},uuid={}{uuid_tail:02x},pci=0000:01:00.0",
                &UUID[..UUID.len() - 2]
            )
        };
        let (g0, g1) = (gpu(0, 1, 0x10), gpu(1, 2, 0x11));
        let nv = |extra: &[(&str, &str)]| {
            let mut v = vec![("--gpu-broker", "/b"), ("--nvidia-driver", "580.196.11")];
            v.extend_from_slice(extra);
            flags(&v)
        };
        assert!(
            nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &g1)])
                .unwrap()
                .is_some()
        );

        let refused = |got: Result<Option<SandboxGpus>, String>, want: &str| {
            let err = got.expect_err(want);
            assert!(err.contains(want), "{err:?} does not say {want:?}");
        };
        refused(flags(&[("--nvidia-gpu", &g0)]), "need `--gpu-broker");
        refused(
            flags(&[("--nvidia-driver-layer", "/opt/nv")]),
            "need `--gpu-broker",
        );
        refused(flags(&[("--gpu-broker", "/b")]), "needs `--nvidia-gpu` or");
        refused(
            flags(&[("--gpu-broker", "/b"), ("--nvidia-gpu", &g0)]),
            "needs `--nvidia-driver",
        );
        refused(
            flags(&[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "1.2.3"),
                ("--nvidia-gpu", &g0),
            ]),
            "--nvidia-driver",
        );
        refused(nv(&[]), "at least one");
        refused(
            nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &g0)]),
            "minor 0 given twice",
        );
        refused(
            nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &gpu(1, 1, 0x11))]),
            "id 0x1 given twice",
        );
        refused(
            nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &gpu(1, 2, 0x10))]),
            "a uuid given twice",
        );
        // Duplicate guest-uuid across entries.
        refused(
            nv(&[
                ("--nvidia-gpu", &format!("{g0},guest-uuid={GUEST_UUID}")),
                ("--nvidia-gpu", &format!("{g1},guest-uuid={GUEST_UUID}")),
            ]),
            "a guest-uuid given twice",
        );
        // guest-uuid colliding with another GPU's effective (host) UUID.
        refused(
            nv(&[
                ("--nvidia-gpu", &g0),
                ("--nvidia-gpu", &format!("{g1},guest-uuid={UUID}")),
            ]),
            "guest-visible UUID collides",
        );
        // Duplicate guest-pci across entries.
        refused(
            nv(&[
                ("--nvidia-gpu", &format!("{g0},guest-pci=0000:00:01.0")),
                ("--nvidia-gpu", &format!("{g1},guest-pci=0000:00:01.0")),
            ]),
            "a guest-pci given twice",
        );
        // Malformed guest-uuid, guest-pci, mig.
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},guest-uuid=not-a-uuid"))]),
            "bad guest-uuid",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},guest-pci=0000:zz:00.0"))]),
            "bad guest-pci",
        );
        refused(nv(&[("--nvidia-gpu", &format!("{g0},mig=1"))]), "bad mig");
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:2:bad-uuid"))]),
            "bad mig",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:2:{MIG_UUID}:extra"))]),
            "bad mig",
        );
        // mig-caps validation: requires mig, non-zero distinct minors, no cross-GPU reuse.
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig-caps=12:13"))]),
            "`mig-caps` requires `mig`",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=0:13"))]),
            "bad mig-caps",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:0"))]),
            "bad mig-caps",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:12"))]),
            "bad mig-caps",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=012:13"))]),
            "bad mig-caps",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:13:14"))]),
            "bad mig-caps",
        );
        refused(
            nv(&[
                ("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:13")),
                ("--nvidia-gpu", &format!("{g1},mig=2:0,mig-caps=13:14")),
            ]),
            "mig-cap minor 13 given twice",
        );
        // Duplicate MIG UUID across two GPUs must be rejected.
        refused(
            nv(&[
                ("--nvidia-gpu", &format!("{g0},mig=1:0:{MIG_UUID}")),
                ("--nvidia-gpu", &format!("{g1},mig=2:0:{MIG_UUID}")),
            ]),
            "guest-visible UUID collides",
        );
        // MIG UUID colliding with another GPU's guest-uuid must be rejected.
        let mig_as_gpu_uuid = MIG_UUID.replacen("MIG-", "GPU-", 1);
        refused(
            nv(&[
                ("--nvidia-gpu", &format!("{g0},mig=1:0:{MIG_UUID}")),
                (
                    "--nvidia-gpu",
                    &format!("{g1},guest-uuid={mig_as_gpu_uuid}"),
                ),
            ]),
            "guest-visible UUID collides",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},minor=7"))]),
            "key `minor` given twice",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("minor=0,id=1,uuid={UUID}"))]),
            "needs minor=",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},pci-id=10de:0"))]),
            "bad pci-id",
        );
        refused(
            nv(&[("--nvidia-gpu", &format!("{g0},bogus=1"))]),
            "unknown key",
        );
        let many: Vec<String> = (0..33).map(|i| gpu(i, i + 1, i as u8)).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|g| ("--nvidia-gpu", g.as_str())).collect();
        refused(nv(&many), "at most 32");
        assert!(nv(&many[..32]).unwrap().is_some());
        refused(
            nv(&[("--nvidia-gpu", &g0), ("--dxg-adapter", "0:1")]),
            "not both",
        );
        refused(
            flags(&[
                ("--gpu-broker", "/b"),
                ("--dxg-adapter", "0:1"),
                ("--nvidia-driver-layer", "/opt/nv"),
            ]),
            "not both",
        );
        refused(
            nv(&[("--nvidia-gpu", &g0), ("--nvidia-dev-dir", "dev")]),
            "absolute",
        );
        refused(
            nv(&[
                ("--nvidia-gpu", &g0),
                ("--nvidia-driver-layer", "rel/layer"),
            ]),
            "absolute",
        );
        refused(
            nv(&[
                ("--nvidia-gpu", &g0),
                ("--nvidia-driver-layer", "/a"),
                ("--nvidia-driver-layer", "/b"),
            ]),
            "duplicate flag",
        );
        refused(
            flags(&[("--gpu-broker", "/b"), ("--dxg-adapter", "zz")]),
            "expected <high>:<low>",
        );
        refused(
            flags(&[
                ("--gpu-broker", "/b"),
                ("--dxg-adapter", "0:1"),
                ("--dxg-adapter", "0:01"),
            ]),
            "given twice",
        );
        refused(
            flags(&[("--gpu-broker", "/b"), ("--gpu-broker", "/c")]),
            "duplicate flag",
        );
        refused(flags(&[("--gpu-broker", "")]), "needs a value");
    }

    #[test]
    fn validate_and_stage_driver_layer_wrappers() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-gpu-sandbox-layer-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());

        let Some(arch) = DriverLayerArch::host_default() else {
            return;
        };
        let src_root = root.join("host");
        let lib_dir = src_root.join(arch.default_host_lib_dirs()[0]);
        let bin_dir = src_root.join(DriverLayerArch::default_host_bin_dirs()[0]);
        fs::create_dir_all(&lib_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        // Minimal valid ELF64 ET_DYN header matching host arch.
        let mut elf = vec![0u8; 64];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&arch.elf_machine().to_le_bytes());
        fs::write(lib_dir.join("libcuda.so.580.196.11"), &elf).unwrap();
        fs::write(lib_dir.join("libnvidia-ml.so.580.196.11"), &elf).unwrap();
        fs::write(bin_dir.join("nvidia-smi"), &elf).unwrap();

        let spec = format!("minor=0,id=1,uuid={UUID},pci=0000:01:00.0");
        let sandbox = flags(&[
            ("--gpu-broker", "/b"),
            ("--nvidia-driver", "580.196.11"),
            ("--nvidia-driver-layer", src_root.to_str().unwrap()),
            ("--nvidia-gpu", &spec),
        ])
        .unwrap()
        .unwrap();

        let manifest = sandbox
            .validate_driver_layer()
            .expect("validate driver layer")
            .expect("Some(manifest)");
        assert_eq!(manifest.driver_version, "580.196.11");
        assert!(manifest.entries.iter().any(|e| e.name == "libcuda.so"));

        let staged = root.join("staged");
        sandbox
            .stage_driver_layer(&staged, MaterializeMode::Copy)
            .expect("stage driver layer")
            .expect("Some(manifest)");
        let expected_lib = staged
            .join(arch.default_guest_lib_dir().trim_start_matches('/'))
            .join("libcuda.so.580.196.11");
        assert!(expected_lib.is_file());
    }
}
