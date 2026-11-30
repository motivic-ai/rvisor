//! Fast zero-benchmark Linux sysfs/procfs/PCI [`HostHardwareFacts`] collector.
//!
//! Booting workers call [`collect_linux_host_facts`] (or [`collect_host_hardware_facts`] with
//! explicit roots in tests) to gather cheap hardware facts in milliseconds and verify them
//! directly against [`crate::MachineRegistry::verify_hello_facts`].

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rvisor_protocol::{GpuSlotClass, HostProbe};

use crate::registry::{ARCH_AARCH64, ARCH_X86_64, cpu_caps};
use crate::verify::HostHardwareFacts;
use crate::version::BinaryVersion;

/// NVIDIA PCI vendor ID (`0x10de`).
const PCI_VENDOR_NVIDIA: u16 = 0x10de;
/// PCI class/subclass for VGA-compatible controller (`0x0300xx`).
const PCI_CLASS_VGA: u32 = 0x0300;
/// PCI class/subclass for 3D controller (`0x0302xx`).
const PCI_CLASS_3D_CONTROLLER: u32 = 0x0302;

/// Virtual/pseudo block device prefixes excluded from ephemeral disk accounting.
const SKIPPED_BLOCK_PREFIXES: &[&str] = &["loop", "ram", "dm-", "zram", "sr", "fd"];

/// Filesystem roots and optional overrides used by [`collect_host_hardware_facts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsProbePaths {
    /// Root of procfs (default `/proc`).
    pub proc_root: PathBuf,
    /// Root of sysfs (default `/sys`).
    pub sys_root: PathBuf,
    /// Optional architecture override (`None` defaults to the compile-time target architecture).
    pub arch_override: Option<String>,
    /// Optional ephemeral disk capacity override in MiB (when the caller already knows the
    /// mounted ephemeral volume size).
    pub ephemeral_disk_mib_override: Option<u64>,
}

impl Default for SysfsProbePaths {
    fn default() -> Self {
        Self::linux_default()
    }
}

impl SysfsProbePaths {
    /// Default Linux `/proc` and `/sys` roots with compile-time architecture detection.
    pub fn linux_default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            sys_root: PathBuf::from("/sys"),
            arch_override: None,
            ephemeral_disk_mib_override: None,
        }
    }

    /// Construct probe paths from explicit procfs and sysfs roots (useful for synthetic tests).
    pub fn from_roots(proc_root: impl Into<PathBuf>, sys_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            sys_root: sys_root.into(),
            arch_override: None,
            ephemeral_disk_mib_override: None,
        }
    }

    /// Override the detected CPU architecture string (for example `"x86_64"` or `"aarch64"`).
    pub fn with_arch(mut self, arch: impl Into<String>) -> Self {
        self.arch_override = Some(arch.into());
        self
    }

    /// Override the probed ephemeral disk capacity in MiB.
    pub const fn with_ephemeral_disk_mib(mut self, disk_mib: u64) -> Self {
        self.ephemeral_disk_mib_override = Some(disk_mib);
        self
    }
}

/// Error returned when probing Linux sysfs/procfs/PCI hardware facts fails.
#[derive(Debug)]
pub enum ProbeError {
    /// Reading a required sysfs or procfs path failed.
    Io { path: PathBuf, source: io::Error },
    /// A sysfs or procfs file contained malformed or missing data.
    Parse { field: &'static str, detail: String },
    /// Host or override architecture is unsupported.
    UnsupportedArch(String),
    /// Multiple distinct GPU models were detected on the same host.
    HeterogeneousGpus { first: String, other: String },
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "failed to read '{}': {source}", path.display())
            }
            Self::Parse { field, detail } => {
                write!(f, "failed to parse {field}: {detail}")
            }
            Self::UnsupportedArch(arch) => {
                write!(f, "unsupported host architecture '{arch}'")
            }
            Self::HeterogeneousGpus { first, other } => {
                write!(
                    f,
                    "heterogeneous GPUs detected on host: '{first}' and '{other}'"
                )
            }
        }
    }
}

impl std::error::Error for ProbeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Parse a Linux kernel range list (such as `"0"`, `"0-7"`, `"0-15,32-47"`, or `"0,2,4-7"`) into
/// the total count of items represented.
///
/// Rejects empty input, empty segments, reversed ranges (`5-2`), overflow, and malformed tokens.
pub fn parse_cpu_list_count(input: &str) -> Result<u32, ProbeError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ProbeError::Parse {
            field: "cpu_list",
            detail: "empty range list".to_owned(),
        });
    }

    let mut total: u32 = 0;
    for token in trimmed.split(',') {
        if token.is_empty() {
            return Err(ProbeError::Parse {
                field: "cpu_list",
                detail: format!("empty segment in '{trimmed}'"),
            });
        }
        let span = if let Some((start_str, end_str)) = token.split_once('-') {
            if end_str.contains('-') {
                return Err(ProbeError::Parse {
                    field: "cpu_list",
                    detail: format!("malformed range token '{token}'"),
                });
            }
            let start = parse_strict_u32(start_str, "cpu_list")?;
            let end = parse_strict_u32(end_str, "cpu_list")?;
            if start > end {
                return Err(ProbeError::Parse {
                    field: "cpu_list",
                    detail: format!("reversed range '{token}'"),
                });
            }
            (end - start)
                .checked_add(1)
                .ok_or_else(|| ProbeError::Parse {
                    field: "cpu_list",
                    detail: format!("range '{token}' overflows u32"),
                })?
        } else {
            let _ = parse_strict_u32(token, "cpu_list")?;
            1
        };

        total = total.checked_add(span).ok_or_else(|| ProbeError::Parse {
            field: "cpu_list",
            detail: format!("total count overflows u32 in '{trimmed}'"),
        })?;
    }

    Ok(total)
}

/// Parse `MemTotal: <N> kB` from `/proc/meminfo` and convert KiB to MiB (`kib / 1024`).
///
/// Fails closed if `MemTotal` is absent, zero, or malformed.
pub fn parse_meminfo_total_mib(input: &str) -> Result<u64, ProbeError> {
    for line in input.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(value_str) = parts.next() else {
            return Err(ProbeError::Parse {
                field: "meminfo.MemTotal",
                detail: "missing numeric value".to_owned(),
            });
        };
        if !value_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ProbeError::Parse {
                field: "meminfo.MemTotal",
                detail: format!("invalid numeric value '{value_str}'"),
            });
        }
        let kib = value_str.parse::<u64>().map_err(|_| ProbeError::Parse {
            field: "meminfo.MemTotal",
            detail: format!("value '{value_str}' overflows u64"),
        })?;
        if kib == 0 {
            return Err(ProbeError::Parse {
                field: "meminfo.MemTotal",
                detail: "MemTotal must be greater than zero".to_owned(),
            });
        }
        if let Some(unit) = parts.next()
            && !unit.eq_ignore_ascii_case("kb")
            && !unit.eq_ignore_ascii_case("kib")
        {
            return Err(ProbeError::Parse {
                field: "meminfo.MemTotal",
                detail: format!("unexpected unit '{unit}' (expected kB)"),
            });
        }
        if let Some(extra) = parts.next() {
            return Err(ProbeError::Parse {
                field: "meminfo.MemTotal",
                detail: format!("unexpected trailing token '{extra}'"),
            });
        }
        return Ok(kib / 1024);
    }

    Err(ProbeError::Parse {
        field: "meminfo.MemTotal",
        detail: "MemTotal entry not found".to_owned(),
    })
}

/// Parse `/proc/cpuinfo` into a [`cpu_caps`] bitmask for `arch`.
///
/// When multiple processor stanzas are present, returns the bitwise intersection across all
/// stanzas so only ISA extensions supported on every reported CPU are advertised.
pub fn parse_cpuinfo_caps_mask(arch: &str, cpuinfo: &str) -> u64 {
    let target_key = match arch {
        ARCH_X86_64 => "flags",
        ARCH_AARCH64 => "Features",
        _ => return 0,
    };

    let mut combined: Option<u64> = None;
    for line in cpuinfo.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim() != target_key {
            continue;
        }

        let mut stanza_mask = 0u64;
        for token in value.split_whitespace() {
            stanza_mask |= match arch {
                ARCH_X86_64 => match token {
                    "sse4_2" => cpu_caps::X86_SSE4_2,
                    "aes" => cpu_caps::X86_AES_NI,
                    "pclmulqdq" => cpu_caps::X86_PCLMULQDQ,
                    "avx2" => cpu_caps::X86_AVX2,
                    "avx512f" => cpu_caps::X86_AVX512F,
                    "avx512_vnni" => cpu_caps::X86_AVX512_VNNI,
                    "avx512_bf16" => cpu_caps::X86_AVX512_BF16,
                    "amx_tile" => cpu_caps::X86_AMX_TILE,
                    _ => 0,
                },
                ARCH_AARCH64 => match token {
                    "asimd" => cpu_caps::ARM64_NEON,
                    "aes" => cpu_caps::ARM64_CRYPTO_AES,
                    "atomics" => cpu_caps::ARM64_LSE,
                    "asimddp" => cpu_caps::ARM64_DOTPROD,
                    "bf16" => cpu_caps::ARM64_BF16,
                    "sve" => cpu_caps::ARM64_SVE,
                    "sve2" => cpu_caps::ARM64_SVE2,
                    _ => 0,
                },
                _ => 0,
            };
        }

        combined = Some(match combined {
            Some(acc) => acc & stanza_mask,
            None => stanza_mask,
        });
    }

    combined.unwrap_or(0)
}

/// Map an NVIDIA (`0x10de`) PCI device ID to the canonical `gpu_kind` string used in
/// [`crate::MachineRegistry::builtin`].
pub const fn nvidia_gpu_kind_from_pci_device(device_id: u16) -> Option<&'static str> {
    match device_id {
        0x1eb8 => Some("nvidia-t4"),
        0x2237 => Some("nvidia-a10g"),
        0x27b8 => Some("nvidia-l4"),
        0x26b9 => Some("nvidia-l40s"),
        0x20b0 | 0x20b2 | 0x20b5 | 0x20f1 => Some("nvidia-a100"),
        0x2330 | 0x2331 | 0x2324 | 0x2335 => Some("nvidia-h100"),
        0x233b => Some("nvidia-h200"),
        0x2901 => Some("nvidia-b200"),
        _ => None,
    }
}

/// Probe `<sys_root>/bus/pci/devices` for attached NVIDIA GPUs.
///
/// Returns `Ok((None, 0))` if the PCI bus directory does not exist (for example on minimal VMs)
/// or no NVIDIA display/3D accelerators are attached. Fails closed with
/// [`ProbeError::HeterogeneousGpus`] if multiple distinct GPU models are present.
pub fn probe_pci_gpus(sys_root: &Path) -> Result<(Option<String>, u16), ProbeError> {
    let pci_dir = sys_root.join("bus/pci/devices");
    let entries = match read_dir_sorted(&pci_dir) {
        Ok(entries) => entries,
        Err(ProbeError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok((None, 0));
        }
        Err(err) => return Err(err),
    };

    let mut gpu_kind: Option<String> = None;
    let mut gpu_count: u16 = 0;

    for dev_path in entries {
        let Some(vendor_raw) = read_optional_to_string(&dev_path.join("vendor"))? else {
            continue;
        };
        let Some(device_raw) = read_optional_to_string(&dev_path.join("device"))? else {
            continue;
        };
        let Some(class_raw) = read_optional_to_string(&dev_path.join("class"))? else {
            continue;
        };

        let vendor = parse_hex_u16(&vendor_raw, "pci.vendor")?;
        if vendor != PCI_VENDOR_NVIDIA {
            continue;
        }

        let class = parse_hex_u32(&class_raw, "pci.class")?;
        let base_and_sub = class >> 8;
        if base_and_sub != PCI_CLASS_VGA && base_and_sub != PCI_CLASS_3D_CONTROLLER {
            continue;
        }

        let device = parse_hex_u16(&device_raw, "pci.device")?;
        let kind = nvidia_gpu_kind_from_pci_device(device)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("nvidia-0x{device:04x}"));

        if let Some(ref existing) = gpu_kind {
            if existing != &kind {
                return Err(ProbeError::HeterogeneousGpus {
                    first: existing.clone(),
                    other: kind,
                });
            }
        } else {
            gpu_kind = Some(kind);
        }

        gpu_count = gpu_count.checked_add(1).ok_or_else(|| ProbeError::Parse {
            field: "pci.gpu_count",
            detail: "GPU count overflows u16".to_owned(),
        })?;
    }

    Ok((gpu_kind, gpu_count))
}

/// Map a [`GpuSlotClass`] to the canonical `gpu_kind` string used in [`crate::MachineRegistry`].
///
/// For NVIDIA (`0x10de`) devices, resolves via [`nvidia_gpu_kind_from_pci_device`] (falling back
/// to `"nvidia-0xXXXX"`). For non-NVIDIA devices, falls back to `slot.model` or `"pci-VVVV:DDDD"`.
pub fn gpu_kind_from_slot_class(slot: &GpuSlotClass) -> String {
    if slot.class.pci_vendor_id == PCI_VENDOR_NVIDIA {
        nvidia_gpu_kind_from_pci_device(slot.class.pci_device_id)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("nvidia-0x{:04x}", slot.class.pci_device_id))
    } else if !slot.model.is_empty() {
        slot.model.clone()
    } else {
        format!(
            "pci-{:04x}:{:04x}",
            slot.class.pci_vendor_id, slot.class.pci_device_id
        )
    }
}

/// Derive `(observed_gpu_kind, observed_gpu_count)` suitable for [`HostHardwareFacts`] from a
/// slice of [`GpuSlotClass`] entries and the host's physical `physical_gpu_count`.
///
/// - Multiple slot classes from the same physical GPU family (for example whole-card H100 slots
///   plus H100 MIG `1g.10gb` slices) share one canonical `gpu_kind` and are accepted cleanly.
/// - Distinct GPU hardware families on the same host fail closed with
///   [`ProbeError::HeterogeneousGpus`].
/// - When `physical_gpu_count > 0`, it is preserved as `observed_gpu_count` (since MIG slices
///   multiply slot count above physical GPU count). When `physical_gpu_count == 0` and
///   `gpu_classes` is non-empty, whole-card slot counts are summed (or all slot counts if only
///   MIG slices are reported).
pub fn gpu_facts_from_slot_classes(
    gpu_classes: &[GpuSlotClass],
    physical_gpu_count: u16,
) -> Result<(Option<String>, u16), ProbeError> {
    if gpu_classes.is_empty() {
        return Ok((None, physical_gpu_count));
    }

    let mut gpu_kind: Option<String> = None;
    let mut whole_card_count: u16 = 0;
    let mut total_slot_count: u16 = 0;

    for slot in gpu_classes {
        let kind = gpu_kind_from_slot_class(slot);
        if let Some(ref existing) = gpu_kind {
            if existing != &kind {
                return Err(ProbeError::HeterogeneousGpus {
                    first: existing.clone(),
                    other: kind,
                });
            }
        } else {
            gpu_kind = Some(kind);
        }

        if slot.class.mig_profile.is_empty() {
            whole_card_count =
                whole_card_count
                    .checked_add(slot.count)
                    .ok_or_else(|| ProbeError::Parse {
                        field: "gpu_classes.count",
                        detail: "GPU count overflows u16".to_owned(),
                    })?;
        }
        total_slot_count =
            total_slot_count
                .checked_add(slot.count)
                .ok_or_else(|| ProbeError::Parse {
                    field: "gpu_classes.count",
                    detail: "GPU slot count overflows u16".to_owned(),
                })?;
    }

    let observed_count = if physical_gpu_count > 0 {
        physical_gpu_count
    } else if whole_card_count > 0 {
        whole_card_count
    } else {
        total_slot_count
    };

    Ok((gpu_kind, observed_count))
}

/// Derive `(observed_gpu_kind, observed_gpu_count)` from [`HostProbe::gpu_classes`] and
/// [`HostProbe::gpu_count`].
pub fn gpu_facts_from_host_probe(probe: &HostProbe) -> Result<(Option<String>, u16), ProbeError> {
    gpu_facts_from_slot_classes(&probe.gpu_classes, probe.gpu_count)
}

/// Probe `<sys_root>/block/*` and sum non-removable, non-pseudo block device capacities in MiB.
///
/// Skips `loop*`, `ram*`, `dm-*`, `zram*`, `sr*`, `fd*`, and devices with `removable == "1"`.
/// Returns `Ok(0)` if `<sys_root>/block` does not exist.
pub fn probe_ephemeral_disk_mib(sys_root: &Path) -> Result<u64, ProbeError> {
    let block_dir = sys_root.join("block");
    let entries = match read_dir_sorted(&block_dir) {
        Ok(entries) => entries,
        Err(ProbeError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(0);
        }
        Err(err) => return Err(err),
    };

    let mut total_sectors: u64 = 0;

    for dev_path in entries {
        let Some(name) = dev_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if SKIPPED_BLOCK_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }

        if let Some(removable) = read_optional_to_string(&dev_path.join("removable"))?
            && removable.trim() == "1"
        {
            continue;
        }

        let Some(size_raw) = read_optional_to_string(&dev_path.join("size"))? else {
            continue;
        };
        let sectors = parse_strict_u64(size_raw.trim(), "block.size")?;
        total_sectors = total_sectors.saturating_add(sectors);
    }

    Ok(total_sectors / 2048)
}

/// Collect [`HostHardwareFacts`] from the sysfs/procfs roots configured in `paths`.
pub fn collect_host_hardware_facts(
    machine_type: impl Into<String>,
    binary_version: BinaryVersion,
    paths: &SysfsProbePaths,
) -> Result<HostHardwareFacts, ProbeError> {
    let arch = match &paths.arch_override {
        Some(arch) => arch.clone(),
        None => default_host_arch()?.to_owned(),
    };

    let cpu_online_path = paths.sys_root.join("devices/system/cpu/online");
    let cpu_online_raw = read_required_to_string(&cpu_online_path)?;
    let observed_vcpus = parse_cpu_list_count(&cpu_online_raw)?;

    let meminfo_path = paths.proc_root.join("meminfo");
    let meminfo_raw = read_required_to_string(&meminfo_path)?;
    let observed_ram_mib = parse_meminfo_total_mib(&meminfo_raw)?;

    let cpuinfo_path = paths.proc_root.join("cpuinfo");
    let cpuinfo_raw = read_required_to_string(&cpuinfo_path)?;
    let observed_cpu_caps_mask = parse_cpuinfo_caps_mask(&arch, &cpuinfo_raw);

    let observed_numa_nodes = probe_numa_nodes(&paths.sys_root)?;
    let (observed_gpu_kind, observed_gpu_count) = probe_pci_gpus(&paths.sys_root)?;
    let observed_disk_mib = match paths.ephemeral_disk_mib_override {
        Some(mib) => mib,
        None => probe_ephemeral_disk_mib(&paths.sys_root)?,
    };

    Ok(HostHardwareFacts {
        machine_type: machine_type.into(),
        arch,
        observed_vcpus,
        observed_ram_mib,
        observed_disk_mib,
        observed_cpu_caps_mask,
        observed_numa_nodes,
        observed_gpu_kind,
        observed_gpu_count,
        binary_version,
    })
}

/// Collect [`HostHardwareFacts`] from the live Linux host (`/proc` and `/sys`).
pub fn collect_linux_host_facts(
    machine_type: impl Into<String>,
    binary_version: BinaryVersion,
) -> Result<HostHardwareFacts, ProbeError> {
    collect_host_hardware_facts(
        machine_type,
        binary_version,
        &SysfsProbePaths::linux_default(),
    )
}

fn default_host_arch() -> Result<&'static str, ProbeError> {
    #[cfg(target_arch = "x86_64")]
    {
        Ok(ARCH_X86_64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Ok(ARCH_AARCH64)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Err(ProbeError::UnsupportedArch(
            std::env::consts::ARCH.to_owned(),
        ))
    }
}

fn probe_numa_nodes(sys_root: &Path) -> Result<u16, ProbeError> {
    let node_dir = sys_root.join("devices/system/node");
    let node_online = node_dir.join("online");
    match fs::read_to_string(&node_online) {
        Ok(raw) => {
            let count = parse_cpu_list_count(&raw)?;
            u16::try_from(count).map_err(|_| ProbeError::Parse {
                field: "numa.online",
                detail: format!("NUMA node count {count} overflows u16"),
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound && !node_dir.exists() => Ok(1),
        Err(source) => Err(ProbeError::Io {
            path: node_online,
            source,
        }),
    }
}

fn read_required_to_string(path: &Path) -> Result<String, ProbeError> {
    fs::read_to_string(path).map_err(|source| ProbeError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn read_optional_to_string(path: &Path) -> Result<Option<String>, ProbeError> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ProbeError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>, ProbeError> {
    let read_dir = fs::read_dir(dir).map_err(|source| ProbeError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|source| ProbeError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

fn parse_strict_u32(s: &str, field: &'static str) -> Result<u32, ProbeError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProbeError::Parse {
            field,
            detail: format!("invalid unsigned integer '{s}'"),
        });
    }
    s.parse::<u32>().map_err(|_| ProbeError::Parse {
        field,
        detail: format!("integer '{s}' overflows u32"),
    })
}

fn parse_strict_u64(s: &str, field: &'static str) -> Result<u64, ProbeError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProbeError::Parse {
            field,
            detail: format!("invalid unsigned integer '{s}'"),
        });
    }
    s.parse::<u64>().map_err(|_| ProbeError::Parse {
        field,
        detail: format!("integer '{s}' overflows u64"),
    })
}

fn parse_hex_u16(raw: &str, field: &'static str) -> Result<u16, ProbeError> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ProbeError::Parse {
            field,
            detail: format!("invalid hex u16 '{trimmed}'"),
        });
    }
    u16::from_str_radix(hex, 16).map_err(|_| ProbeError::Parse {
        field,
        detail: format!("hex value '{trimmed}' overflows u16"),
    })
}

fn parse_hex_u32(raw: &str, field: &'static str) -> Result<u32, ProbeError> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ProbeError::Parse {
            field,
            detail: format!("invalid hex u32 '{trimmed}'"),
        });
    }
    u32::from_str_radix(hex, 16).map_err(|_| ProbeError::Parse {
        field,
        detail: format!("hex value '{trimmed}' overflows u32"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_list_count_valid_and_invalid() {
        assert_eq!(parse_cpu_list_count("0\n").unwrap(), 1);
        assert_eq!(parse_cpu_list_count("0-7").unwrap(), 8);
        assert_eq!(parse_cpu_list_count("0-15,32-47\n").unwrap(), 32);
        assert_eq!(parse_cpu_list_count("0,2,4-7").unwrap(), 6);

        assert!(parse_cpu_list_count("").is_err());
        assert!(parse_cpu_list_count("   \n").is_err());
        assert!(parse_cpu_list_count("5-2").is_err());
        assert!(parse_cpu_list_count("0,,2").is_err());
        assert!(parse_cpu_list_count("0-1-2").is_err());
        assert!(parse_cpu_list_count("abc").is_err());
        assert!(parse_cpu_list_count("0-4294967295").is_err());
    }

    #[test]
    fn meminfo_total_mib_valid_and_invalid() {
        let meminfo = "MemTotal:       67108864 kB\nMemFree:        65000000 kB\n";
        assert_eq!(parse_meminfo_total_mib(meminfo).unwrap(), 65_536);

        assert!(parse_meminfo_total_mib("MemFree: 1024 kB\n").is_err());
        assert!(parse_meminfo_total_mib("MemTotal: 0 kB\n").is_err());
        assert!(parse_meminfo_total_mib("MemTotal: abc kB\n").is_err());
        assert!(parse_meminfo_total_mib("MemTotal: 1024 MB\n").is_err());
    }

    #[test]
    fn cpuinfo_caps_mask_intersects_stanzas() {
        let x86 = "\
processor\t: 0
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16 amx_tile

processor\t: 1
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16
";
        assert_eq!(
            parse_cpuinfo_caps_mask(ARCH_X86_64, x86),
            cpu_caps::X86_AVX512_AI
        );

        let arm64 = "\
processor\t: 0
Features\t: fp asimd aes atomics asimddp bf16 sve sve2

processor\t: 1
Features\t: fp asimd aes atomics asimddp bf16 sve
";
        assert_eq!(
            parse_cpuinfo_caps_mask(ARCH_AARCH64, arm64),
            cpu_caps::ARM64_GRAVITON3_SET
        );

        assert_eq!(parse_cpuinfo_caps_mask("riscv64", x86), 0);
        assert_eq!(parse_cpuinfo_caps_mask(ARCH_X86_64, ""), 0);
    }

    #[test]
    fn nvidia_pci_device_mapping() {
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x1eb8), Some("nvidia-t4"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2237), Some("nvidia-a10g"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x27b8), Some("nvidia-l4"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x26b9), Some("nvidia-l40s"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b0), Some("nvidia-a100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b2), Some("nvidia-a100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b5), Some("nvidia-a100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x20f1), Some("nvidia-a100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2330), Some("nvidia-h100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2331), Some("nvidia-h100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2324), Some("nvidia-h100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2335), Some("nvidia-h100"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x233b), Some("nvidia-h200"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x2901), Some("nvidia-b200"));
        assert_eq!(nvidia_gpu_kind_from_pci_device(0x9999), None);
    }
}
