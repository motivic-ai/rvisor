//! Zero-dependency Linux NVIDIA Resource Manager (RM) inventory and topology query helper.
//!
//! Queries per-GPU `gpu_id`, PCI bus location, UUID, MIG mode, total VRAM, active NVLink
//! count, NVLink fabric probe info, and pairwise P2P capabilities directly from
//! `/dev/nvidiactl` and `/dev/nvidia<minor>` via Linux `ioctl(2)` without spawning
//! `nvidia-smi` or linking `libnvidia-ml.so`.
//!
//! All wire-format parsers and encoders live in [`wire`] (pure Rust with zero `unsafe`,
//! compiled on every target including macOS). Only the Linux `ioctl(2)` driver invocation
//! in `linux` is gated under `#[cfg(target_os = "linux")]`.

use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
pub mod wire;

pub(crate) use wire::parse_gpu_uuid;
pub use wire::*;

/// NVIDIA fixed character major (`NV_MAJOR_DEVICE_NUMBER`).
pub const NVIDIA_FRONTEND_MAJOR: u32 = 195;
/// Minor of `/dev/nvidiactl` (`NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE`).
pub const NVIDIA_CTL_MINOR: u32 = 255;

/// Character-device metadata returned by `fstat(2)` on an opened descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceStat {
    pub is_char_device: bool,
    pub major: u32,
    pub minor: u32,
}

/// Expected NVIDIA character device identity implied by a device path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectedNvidiaNode {
    /// `/dev/nvidiactl` -> char `(195, 255)`.
    Ctl,
    /// `/dev/nvidia<minor>` (`0..=254`) -> char `(195, minor)`.
    Card(u32),
    /// `/dev/nvidia-uvm` -> char `(nvidia-uvm major, 0)`.
    Uvm,
    /// `/dev/nvidia-uvm-tools` -> char `(nvidia-uvm major, 1)`.
    UvmTools,
    /// `/dev/nvidia-caps/nvidia-cap<minor>` -> char `(nvidia-caps major, minor)`.
    MigCap(u32),
}

/// `NV2080_CTRL_GPU_INFO_GPU_SMC_MODE_*` from `ctrl2080gpu.h:169-173` (615.71.09).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigMode {
    Unsupported,
    Enabled,
    Disabled,
    EnablePending,
    DisablePending,
    Unknown(u32),
}

/// One valid card entry parsed from `NV_ESC_CARD_INFO`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CardInfoEntry {
    pub minor_number: u32,
    pub gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
}

/// Pairwise P2P capability entry decoded from `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P2pPairCaps {
    pub gpu_id_a: u32,
    pub gpu_id_b: u32,
    pub caps_mask: u32,
}

impl P2pPairCaps {
    /// Returns `true` if direct NVLink P2P is supported between this pair.
    #[must_use]
    pub const fn has_nvlink(&self) -> bool {
        (self.caps_mask & P2P_CAPS_NVLINK_SUPPORTED) != 0
    }

    /// Returns `true` if indirect NVLink P2P is supported between this pair.
    #[must_use]
    pub const fn has_indirect_nvlink(&self) -> bool {
        (self.caps_mask & P2P_CAPS_INDIRECT_NVLINK_SUPPORTED) != 0
    }

    /// Returns `true` if either direct or indirect NVLink P2P is supported.
    #[must_use]
    pub const fn has_any_nvlink(&self) -> bool {
        self.has_nvlink() || self.has_indirect_nvlink()
    }

    /// Returns `true` if PCIe P2P (standard or BAR1) is supported between this pair.
    #[must_use]
    pub const fn has_pcie_p2p(&self) -> bool {
        (self.caps_mask & (P2P_CAPS_PCI_SUPPORTED | P2P_CAPS_PCI_BAR1_SUPPORTED)) != 0
    }

    /// Returns `true` if chip-to-chip (C2C) P2P is supported between this pair.
    #[must_use]
    pub const fn has_c2c(&self) -> bool {
        (self.caps_mask & P2P_CAPS_C2C_SUPPORTED) != 0
    }
}

/// Multi-node NVLink fabric probe identity decoded from
/// `NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpuFabricProbeInfo {
    pub cluster_uuid: [u8; 16],
    pub fabric_partition_id: u16,
    pub fabric_clique_id: u32,
    pub fabric_caps: u64,
}

/// Per-GPU driver details returned by [`query_nvidia_gpus`] and [`query_nvidia_topology`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueriedNvidiaGpu {
    pub minor_number: u32,
    pub gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub vram_bytes: Option<u64>,
    pub uuid_ascii: Option<String>,
    pub uuid_binary: Option<[u8; 16]>,
    pub mig_mode: Option<MigMode>,
    pub nvlink_active_links: u16,
    pub fabric_probe: Option<GpuFabricProbeInfo>,
}

impl QueriedNvidiaGpu {
    /// Formats the PCI bus address in NVIDIA procfs lowercase hex format (`dddd:bb:ss.f`).
    pub fn bus_location(&self) -> String {
        format!(
            "{:04x}:{:02x}:{:02x}.{:x}",
            self.pci_domain, self.pci_bus, self.pci_slot, self.pci_function
        )
    }
}

/// Host NVIDIA GPU inventory and pairwise P2P topology returned by [`query_nvidia_topology`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QueriedNvidiaTopology {
    pub gpus: Vec<QueriedNvidiaGpu>,
    pub p2p_pairs: Vec<P2pPairCaps>,
}

fn parse_strict_decimal_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok()
}

/// Classifies `path` if its filename names a standard NVIDIA character device node.
#[must_use]
pub fn parse_expected_nvidia_node(path: &Path) -> Option<ExpectedNvidiaNode> {
    let name = path.file_name()?.to_str()?;
    match name {
        "nvidiactl" => Some(ExpectedNvidiaNode::Ctl),
        "nvidia-uvm" => Some(ExpectedNvidiaNode::Uvm),
        "nvidia-uvm-tools" => Some(ExpectedNvidiaNode::UvmTools),
        _ => {
            if let Some(rest) = name.strip_prefix("nvidia")
                && let Some(minor) = parse_strict_decimal_u32(rest)
                && minor < NVIDIA_CTL_MINOR
            {
                return Some(ExpectedNvidiaNode::Card(minor));
            }
            if let Some(rest) = name.strip_prefix("nvidia-cap")
                && path.parent().and_then(|p| p.file_name())
                    == Some(std::ffi::OsStr::new("nvidia-caps"))
                && let Some(minor) = parse_strict_decimal_u32(rest)
            {
                return Some(ExpectedNvidiaNode::MigCap(minor));
            }
            None
        }
    }
}

/// Looks up a dynamic character driver major from the `Character devices:` section of
/// `/proc/devices`.
#[must_use]
pub fn parse_proc_char_major(proc_devices: &str, driver_name: &str) -> Option<u32> {
    for line in proc_devices
        .lines()
        .skip_while(|l| !l.starts_with("Character devices:"))
        .skip(1)
    {
        let mut words = line.split_whitespace();
        let (Some(major), Some(name)) = (words.next(), words.next()) else {
            break;
        };
        if name == driver_name {
            return major.parse().ok();
        }
    }
    None
}

/// Verifies that an opened descriptor's `fstat` metadata matches the NVIDIA device node
/// named by `requested` (or `canonical` when `requested` is an alias).
///
/// - Whenever `stat.is_char_device` is true, an NVIDIA node MUST match its expected
///   `(major, minor)` (catching symlinks or misbound nodes such as `nvidia0 -> nvidia1` or
///   `nvidia0 -> /dev/null`).
/// - Non-character files are refused whenever `require_char_devices` is true or either
///   `requested` or `canonical` lives under `/dev`; unprivileged tests opening regular
///   stand-in files outside `/dev` remain allowed when `require_char_devices` is false.
pub fn validate_opened_nvidia_node(
    requested: &Path,
    canonical: &Path,
    stat: DeviceStat,
    require_char_devices: bool,
    proc_devices: Option<&str>,
) -> std::result::Result<(), String> {
    let expected =
        parse_expected_nvidia_node(requested).or_else(|| parse_expected_nvidia_node(canonical));
    let Some(node) = expected else {
        if require_char_devices && !stat.is_char_device {
            return Err(format!(
                "{}: opened descriptor is not a character device",
                requested.display()
            ));
        }
        return Ok(());
    };

    let must_be_char =
        require_char_devices || requested.starts_with("/dev") || canonical.starts_with("/dev");
    if !stat.is_char_device {
        if must_be_char {
            return Err(format!(
                "{}: opened descriptor is not a character device",
                requested.display()
            ));
        }
        return Ok(());
    }

    let dynamic_major = |driver_name: &str| -> std::result::Result<u32, String> {
        let Some(text) = proc_devices else {
            return Err(format!(
                "{}: opened char device ({},{}) but /proc/devices is unavailable to verify `{driver_name}` major",
                requested.display(),
                stat.major,
                stat.minor
            ));
        };
        parse_proc_char_major(text, driver_name).ok_or_else(|| {
            format!(
                "{}: opened char device ({},{}) but /proc/devices lists no `{driver_name}` driver",
                requested.display(),
                stat.major,
                stat.minor
            )
        })
    };

    match node {
        ExpectedNvidiaNode::Ctl => {
            if stat.major != NVIDIA_FRONTEND_MAJOR || stat.minor != NVIDIA_CTL_MINOR {
                return Err(format!(
                    "{}: opened char device ({},{}), expected ({NVIDIA_FRONTEND_MAJOR},{NVIDIA_CTL_MINOR})",
                    requested.display(),
                    stat.major,
                    stat.minor
                ));
            }
        }
        ExpectedNvidiaNode::Card(minor) => {
            if stat.major != NVIDIA_FRONTEND_MAJOR || stat.minor != minor {
                return Err(format!(
                    "{}: opened char device ({},{}), expected ({NVIDIA_FRONTEND_MAJOR},{minor})",
                    requested.display(),
                    stat.major,
                    stat.minor
                ));
            }
        }
        ExpectedNvidiaNode::Uvm => {
            let expected_major = dynamic_major("nvidia-uvm")?;
            if stat.major != expected_major || stat.minor != 0 {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-uvm ({expected_major},0)",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
        ExpectedNvidiaNode::UvmTools => {
            let expected_major = dynamic_major("nvidia-uvm")?;
            if stat.major != expected_major || stat.minor != 1 {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-uvm-tools ({expected_major},1)",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
        ExpectedNvidiaNode::MigCap(cap_minor) => {
            let expected_major = dynamic_major("nvidia-caps")?;
            if stat.major != expected_major || stat.minor != cap_minor {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-caps ({expected_major},{cap_minor})",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
    }
    Ok(())
}

/// Queries all NVIDIA GPUs and their pairwise P2P capabilities visible under `dev_dir`
/// (normally `/dev`).
///
/// On Linux, opens `<dev_dir>/nvidiactl`, issues `NV_ESC_CARD_INFO`, queries per-card
/// RM details (UUID, MIG mode, VRAM, active NVLink count, NVLink fabric probe info),
/// and when 2 or more GPUs are present tiles `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX`
/// over 8-GPU chunks.
///
/// On non-Linux targets, returns an empty [`QueriedNvidiaTopology`].
#[cfg(target_os = "linux")]
pub fn query_nvidia_topology(dev_dir: &Path) -> io::Result<QueriedNvidiaTopology> {
    linux::query_nvidia_topology(dev_dir)
}

/// Non-Linux stub returning an empty [`QueriedNvidiaTopology`].
#[cfg(not(target_os = "linux"))]
pub fn query_nvidia_topology(_dev_dir: &Path) -> io::Result<QueriedNvidiaTopology> {
    Ok(QueriedNvidiaTopology::default())
}

/// Queries all NVIDIA GPUs visible under `dev_dir` (normally `/dev`).
///
/// Delegates to [`query_nvidia_topology`] and returns its `gpus` list.
pub fn query_nvidia_gpus(dev_dir: &Path) -> io::Result<Vec<QueriedNvidiaGpu>> {
    query_nvidia_topology(dev_dir).map(|t| t.gpus)
}

#[cfg(test)]
mod tests;
