#![forbid(unsafe_code)]

//! Fast, non-blocking host capability probe for one-round-trip worker `join`.
//!
//! Never performs DNS lookups, clock synchronization, huge-page setup, or cache
//! pre-warming on the join critical path.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rvisor_kernel_arch::arm64::CpuFeatures as Arm64CpuFeatures;
use rvisor_kernel_arch::x86_64::CpuFeatures as X86_64CpuFeatures;
use rvisor_protocol::{
    Digest, GpuInterconnectTier, GpuSlotClass, GpuTopologySummary, HostArch, HostProbe,
    MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES,
};
use rvisor_warden_gpu::inventory::{GpuSlotDetail, HostGpuInventory, host_gpu_inventory};
use rvisor_warden_gpu::topology::{
    GpuInterconnectTier as HostInterconnectTier, HostGpuTopology, HostGpuTopologySummary,
};

/// CLI-supplied parameters folded into the host capability probe.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    pub reclaimable: bool,
    pub reclaim_notice_ms: u32,
    pub warden_bin: PathBuf,
}

/// Probe host capabilities rapidly without blocking on network or storage I/O.
pub fn probe_host(opts: &ProbeOptions) -> HostProbe {
    let gpu_classes = detect_gpu_classes();
    let gpu_count = if !gpu_classes.is_empty() {
        gpu_classes
            .iter()
            .fold(0u16, |acc, c| acc.saturating_add(c.count))
    } else {
        detect_gpu_count()
    };
    let gpu_topology = if gpu_count > 0 {
        probe_gpu_topology_from_root(Path::new("/"))
    } else {
        GpuTopologySummary::default()
    };
    probe_with_gpus_and_topology(opts, gpu_count, gpu_classes, gpu_topology)
}

#[allow(dead_code)]
pub(crate) fn probe_with_gpus(
    opts: &ProbeOptions,
    gpu_count: u16,
    gpu_classes: Vec<GpuSlotClass>,
) -> HostProbe {
    probe_with_gpus_and_topology(opts, gpu_count, gpu_classes, GpuTopologySummary::default())
}

pub(crate) fn probe_with_gpus_and_topology(
    opts: &ProbeOptions,
    gpu_count: u16,
    gpu_classes: Vec<GpuSlotClass>,
    gpu_topology: GpuTopologySummary,
) -> HostProbe {
    let arch = detect_arch();
    let total_cpu_millis = detect_cpu_millis();
    let total_memory_mib = detect_memory_mib();
    let (kernel_major, kernel_minor) = detect_kernel_version();
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    let (page_size_bytes, cpu_feature_fingerprint) = {
        let info = rvisor_kernel_platform::arm64_host_info();
        (
            info.page_size_bytes,
            fingerprint_arm64_guest_view(&info.guest_view),
        )
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let (page_size_bytes, cpu_feature_fingerprint) = {
        let info = rvisor_kernel_platform::x86_64_host_info();
        (
            info.page_size_bytes,
            fingerprint_x86_64_guest_view(&info.guest_view),
        )
    };
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    let (page_size_bytes, cpu_feature_fingerprint) = (
        detect_page_size_bytes(),
        detect_cpu_feature_fingerprint(arch),
    );
    let user_va_bits = detect_user_va_bits(arch);
    let has_kvm = detect_kvm_available();
    let warden_build_digest = compute_warden_build_fingerprint(&opts.warden_bin);

    HostProbe {
        arch,
        cpu_feature_fingerprint,
        total_memory_mib,
        total_cpu_millis,
        has_kvm,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: opts.reclaimable,
        reclaim_notice_ms: opts.reclaim_notice_ms,
        gpu_count,
        kernel_major,
        kernel_minor,
        page_size_bytes,
        user_va_bits,
        warden_build_digest,
        gpu_topology,
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

/// Convert a [`HostGpuTopologySummary`] from `rvisor-warden-gpu` into the validated wire
/// [`GpuTopologySummary`] advertised in [`HostProbe`] at worker join (`#2901`).
pub fn summarize_host_gpu_topology(summary: &HostGpuTopologySummary) -> GpuTopologySummary {
    let mut tier = match summary.interconnect_tier {
        HostInterconnectTier::None => GpuInterconnectTier::None,
        HostInterconnectTier::Pcie => GpuInterconnectTier::Pcie,
        HostInterconnectTier::NvLink => GpuInterconnectTier::NvLink,
        HostInterconnectTier::NvSwitch => GpuInterconnectTier::NvSwitch,
        HostInterconnectTier::NvLinkFabric => GpuInterconnectTier::NvLinkFabric,
    };
    let (flags, fabric_domain_hash) = if tier == GpuInterconnectTier::NvLinkFabric {
        match summary.fabric_domain_hash() {
            Some(hash) if hash != 0 => (GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN, hash),
            _ => {
                tier = GpuInterconnectTier::NvSwitch;
                (0, 0)
            }
        }
    } else {
        (0, 0)
    };
    let wire = GpuTopologySummary {
        interconnect_tier: tier,
        flags,
        numa_node_count: summary.numa_node_count,
        nvlink_island_count: summary.nvlink_island_count,
        max_nvlink_island_size: summary.max_nvlink_island_size,
        min_nvlink_links_per_gpu: summary.min_nvlink_links_per_gpu,
        fabric_domain_hash,
    };
    if wire.validate().is_ok() {
        wire
    } else {
        GpuTopologySummary::default()
    }
}

/// Discover a host's [`GpuTopologySummary`] from a pre-probed [`HostGpuInventory`] without
/// opening NVIDIA RM character devices (pure procfs + sysfs facts, fast enough for join).
pub fn probe_gpu_topology_from_inventory(inventory: &HostGpuInventory) -> GpuTopologySummary {
    let Some(nv) = inventory.nvidia.as_ref() else {
        return GpuTopologySummary::default();
    };
    let topo = HostGpuTopology::from_nvidia_host(nv);
    summarize_host_gpu_topology(&topo.summary())
}

/// Discover a host's [`GpuTopologySummary`] from procfs/sysfs under `root` (e.g. `"/"` or a
/// deterministic fake-sysfs directory in tests).
pub fn probe_gpu_topology_from_root(root: &Path) -> GpuTopologySummary {
    let Ok(inventory) = host_gpu_inventory(root) else {
        return GpuTopologySummary::default();
    };
    probe_gpu_topology_from_inventory(&inventory)
}

/// Collect [`rvisor_infra_ami::HostHardwareFacts`] for worker `Hello` verification against the
/// offline [`rvisor_infra_ami::MachineRegistry`].
///
/// On Linux arm64 and x86-64, `observed_cpu_caps_mask` is populated directly from
/// [`rvisor_kernel_platform::arm64_host_info`] (`AT_HWCAP` / `AT_HWCAP2`) or
/// [`rvisor_kernel_platform::x86_64_host_info`] (`CPUID`) instead of parsing `/proc/cpuinfo`.
pub fn probe_host_ami_facts(
    machine_type: impl Into<String>,
    binary_version: rvisor_infra_ami::BinaryVersion,
) -> Result<rvisor_infra_ami::HostHardwareFacts, rvisor_infra_ami::ProbeError> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    let mut facts = rvisor_infra_ami::collect_linux_host_facts(machine_type, binary_version)?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    let facts = rvisor_infra_ami::collect_linux_host_facts(machine_type, binary_version)?;

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        facts.observed_cpu_caps_mask = rvisor_kernel_platform::arm64_host_info().ami_cpu_caps_mask;
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        facts.observed_cpu_caps_mask = rvisor_kernel_platform::x86_64_host_info().ami_cpu_caps_mask;
    }
    Ok(facts)
}

/// Compute the [`rvisor_infra_ami::cpu_caps`] bitmask (`ARM64_*`, bits `32..=38`) from a raw
/// [`Arm64CpuFeatures`] probe via [`rvisor_kernel_platform::arm64_ami_cpu_caps_mask`].
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub const fn ami_cpu_caps_from_arm64_features(features: &Arm64CpuFeatures) -> u64 {
    rvisor_kernel_platform::arm64_ami_cpu_caps_mask(features)
}

/// Compute the [`rvisor_infra_ami::cpu_caps`] bitmask (`X86_*`, bits `0..=7`) from a raw
/// [`X86_64CpuFeatures`] probe via [`rvisor_kernel_platform::x86_64_ami_cpu_caps_mask`].
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub const fn ami_cpu_caps_from_x86_64_features(features: &X86_64CpuFeatures) -> u64 {
    rvisor_kernel_platform::x86_64_ami_cpu_caps_mask(features)
}

/// Derive a default local worker identity without performing DNS resolution.
pub fn default_identity() -> String {
    #[cfg(target_os = "linux")]
    {
        for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
            if let Ok(raw) = fs::read_to_string(path) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    if let Ok(host) = std::env::var("HOSTNAME") {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    format!("rvisor-worker-{}", std::process::id())
}

const fn detect_arch() -> HostArch {
    #[cfg(target_arch = "aarch64")]
    {
        HostArch::Arm64
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        HostArch::X86_64
    }
}

fn detect_cpu_millis() -> u32 {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let millis = cpus.saturating_mul(1000);
    u32::try_from(millis).unwrap_or(u32::MAX).max(1000)
}

fn detect_memory_mib() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(file) = File::open("/proc/meminfo") {
            let mut reader = BufReader::new(file);
            let mut line = String::with_capacity(64);
            // `MemTotal:` is normally the very first line of `/proc/meminfo`.
            for _ in 0..16 {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(mib) = parse_meminfo_line_mib(&line) {
                            return mib;
                        }
                    }
                }
            }
        }
    }
    // Safe non-zero fallback on non-Linux hosts or restricted environments.
    4096
}

/// Parse a single `/proc/meminfo` line (`MemTotal: <N> kB`) into MiB.
pub fn parse_meminfo_line_mib(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("MemTotal:")?;
    let kb_str = rest.split_whitespace().next()?;
    let kb = kb_str.parse::<u64>().ok()?;
    let mib = (kb / 1024).max(1);
    Some(u32::try_from(mib).unwrap_or(u32::MAX))
}

fn detect_kernel_version() -> (u16, u16) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(release) = fs::read_to_string("/proc/sys/kernel/osrelease") {
            let parsed = parse_kernel_version(&release);
            if parsed != (0, 0) {
                return parsed;
            }
        }
        if let Ok(version) = fs::read_to_string("/proc/version") {
            for token in version.split_whitespace() {
                let parsed = parse_kernel_version(token);
                if parsed != (0, 0) {
                    return parsed;
                }
            }
        }
    }
    (0, 0)
}

/// Parse `<major>.<minor>[...]` from a Linux kernel release string.
pub fn parse_kernel_version(s: &str) -> (u16, u16) {
    let trimmed = s.trim();
    let mut parts = trimmed.split('.');
    let Some(maj_str) = parts.next() else {
        return (0, 0);
    };
    let Some(min_raw) = parts.next() else {
        return (0, 0);
    };
    let min_digits: String = min_raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    match (maj_str.parse::<u16>(), min_digits.parse::<u16>()) {
        (Ok(maj), Ok(min)) => (maj, min),
        _ => (0, 0),
    }
}

fn detect_kvm_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
fn detect_page_size_bytes() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(auxv) = fs::read("/proc/self/auxv")
            && let Some(pagesz) = parse_auxv_pagesize(&auxv)
        {
            return pagesz;
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        16_384
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        4096
    }
}

/// Extract `AT_PAGESZ` (tag `6`) from a Linux `/proc/self/auxv` byte stream.
pub fn parse_auxv_pagesize(bytes: &[u8]) -> Option<u32> {
    const AT_NULL: usize = 0;
    const AT_PAGESZ: usize = 6;
    const WORD: usize = std::mem::size_of::<usize>();

    for entry in bytes.as_chunks::<{ WORD * 2 }>().0 {
        let key = usize::from_ne_bytes(entry[..WORD].try_into().ok()?);
        let val = usize::from_ne_bytes(entry[WORD..].try_into().ok()?);
        if key == AT_NULL {
            break;
        }
        if key == AT_PAGESZ && val > 0 {
            return u32::try_from(val).ok();
        }
    }
    None
}

fn detect_user_va_bits(arch: HostArch) -> u8 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(maps) = fs::read_to_string("/proc/self/maps")
            && let Some(bits) = parse_maps_stack_va_bits(&maps)
        {
            return bits;
        }
    }
    match arch {
        HostArch::Arm64 => 48,
        HostArch::X86_64 => 47,
    }
}

/// Infer the host's guest-usable user virtual-address width from the `[stack]`
/// mapping in `/proc/self/maps` (which Linux places right below `TASK_SIZE`).
pub fn parse_maps_stack_va_bits(maps: &str) -> Option<u8> {
    for line in maps.lines() {
        if !line.trim_end().ends_with("[stack]") {
            continue;
        }
        let range = line.split_whitespace().next()?;
        let (_, end_hex) = range.split_once('-')?;
        let end = u64::from_str_radix(end_hex, 16).ok()?;
        let top = end.checked_sub(1)?;
        let bits = u8::try_from(64 - top.leading_zeros()).ok()?;
        if (32..=57).contains(&bits) {
            return Some(bits);
        }
    }
    None
}

fn detect_gpu_count() -> u16 {
    #[cfg(target_os = "linux")]
    {
        // Fast O(1) stat on non-GPU hosts: stop immediately if `/dev/nvidia0` is absent.
        if !Path::new("/dev/nvidia0").exists() {
            return 0;
        }
        let mut count = 0u16;
        for idx in 0..64u16 {
            let path = format!("/dev/nvidia{idx}");
            if Path::new(&path).exists() {
                count += 1;
            } else {
                break;
            }
        }
        count
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Fast, non-blocking host GPU slot class probe for `HostProbe::gpu_classes`.
///
/// Returns an empty vector on non-Linux hosts, hosts without an NVIDIA driver,
/// or hosts with zero assignable GPU slots without ever failing `probe_host`.
pub fn detect_gpu_classes() -> Vec<GpuSlotClass> {
    #[cfg(target_os = "linux")]
    {
        // Fast O(1) stat on non-GPU hosts: avoid scanning procfs/sysfs when NVIDIA is absent.
        if !Path::new("/proc/driver/nvidia/version").exists() {
            return Vec::new();
        }
        probe_gpu_classes_from_root(Path::new("/"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Probe `HostProbe::gpu_classes` from a filesystem `root` (e.g. `"/"` in production
/// or a synthetic procfs/sysfs tree in tests).
///
/// Calls [`rvisor_warden_gpu::inventory::host_gpu_inventory`] and best-effort
/// [`rvisor_warden_gpu::inventory::NvidiaHost::populate_driver_details`], falling back
/// cleanly to sysfs/procfs details if `/dev/nvidiactl` is unavailable and returning an
/// empty vector if the host has no assignable GPUs or procfs/sysfs is absent.
pub fn probe_gpu_classes_from_root(root: &Path) -> Vec<GpuSlotClass> {
    let Ok(mut inv) = host_gpu_inventory(root) else {
        return Vec::new();
    };
    if let Some(ref mut nv) = inv.nvidia {
        // Best-effort RM enrichment; ignore errors when /dev/nvidiactl is absent or unusable.
        let _ = nv.populate_driver_details();
    }
    probe_gpu_classes_from_inventory(&inv)
}

/// Convert assignable NVIDIA slots in `inv` into wire-ordered [`GpuSlotClass`] entries
/// suitable for `HostProbe::gpu_classes`.
///
/// Skips excluded cards, cards without readable PCI IDs, and cards whose strings exceed
/// wire limits. Whole GPUs carry an empty `mig_profile`; MIG slices carry a non-empty
/// profile tag so schedulers and autoscalers treat them as non-checkpointable MIG slots.
pub fn probe_gpu_classes_from_inventory(inv: &HostGpuInventory) -> Vec<GpuSlotClass> {
    let Some(ref nv) = inv.nvidia else {
        return Vec::new();
    };
    if nv.driver_version.len() > MAX_GPU_CLASS_STRING_LEN {
        return Vec::new();
    }
    let assignable = nv.assignable_slots();
    if assignable.is_empty() {
        return Vec::new();
    }

    let mut details: Vec<GpuSlotDetail> = Vec::with_capacity(assignable.len());
    for slot in assignable {
        // `slot_classes` keys each slot by `(host_minor, mig_gi_id)`; deduplicate when
        // a single MIG GPU Instance exposes multiple Compute Instances.
        if details
            .iter()
            .any(|d| (d.host_minor, d.mig_gi_id) == (slot.host_minor, slot.mig_gi_id))
        {
            continue;
        }
        let Some(gpu) = nv.gpus.iter().find(|g| g.device.minor == slot.host_minor) else {
            continue;
        };
        if gpu.excluded
            || gpu.pci_vendor_id.is_none()
            || gpu.pci_device_id.is_none()
            || gpu.model.len() > MAX_GPU_CLASS_STRING_LEN
        {
            continue;
        }
        let gi_ids = gpu.mig_gi_ids();
        let (memory_mib, mig_profile) = match slot.mig_gi_id {
            None => {
                if !gi_ids.is_empty() {
                    continue;
                }
                let mib = gpu
                    .vram_bytes
                    .map_or(0, |b| u32::try_from(b / (1024 * 1024)).unwrap_or(u32::MAX));
                (mib, String::new())
            }
            Some(gi) => {
                if !gi_ids.contains(&gi) {
                    continue;
                }
                let divisor = u64::try_from(gi_ids.len().max(1)).unwrap_or(1);
                let mib = gpu.vram_bytes.map_or(0, |b| {
                    u32::try_from((b / (1024 * 1024)) / divisor).unwrap_or(u32::MAX)
                });
                (mib, "mig".to_owned())
            }
        };
        details.push(GpuSlotDetail {
            host_minor: slot.host_minor,
            mig_gi_id: slot.mig_gi_id,
            memory_mib,
            mig_profile,
        });
    }

    if details.is_empty() {
        return Vec::new();
    }
    match inv.slot_classes(&details) {
        Ok(classes) => classes,
        Err(_) => {
            // If a host somehow exceeds `MAX_GPU_SLOT_CLASSES`, truncate gracefully.
            let mut classes = Vec::new();
            for detail in details {
                if let Ok(mut one) = inv.slot_classes(&[detail])
                    && let Some(c) = one.pop()
                {
                    if let Some(existing) = classes
                        .iter_mut()
                        .find(|e: &&mut GpuSlotClass| e.class == c.class)
                    {
                        existing.count = existing.count.saturating_add(c.count);
                    } else if classes.len() < MAX_GPU_SLOT_CLASSES {
                        classes.push(c);
                    }
                }
            }
            classes.sort_by(|a, b| a.class.cmp(&b.class));
            classes
        }
    }
}

/// Everywhere else: the first `flags` / `Features` line of `/proc/cpuinfo` (or the host
/// architecture name on non-Linux hosts).
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
fn detect_cpu_feature_fingerprint(arch: HostArch) -> Digest {
    let mut input = Vec::with_capacity(512);
    input.push(arch as u8);

    #[cfg(target_os = "linux")]
    {
        if let Ok(file) = File::open("/proc/cpuinfo") {
            let mut reader = BufReader::new(file);
            let mut line = String::with_capacity(256);
            // Read only the first CPU stanza so multi-socket hosts stay fast.
            for _ in 0..64 {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if trimmed.starts_with("flags") || trimmed.starts_with("Features") {
                            input.extend_from_slice(trimmed.as_bytes());
                            break;
                        }
                    }
                }
            }
        }
    }

    if input.len() == 1 {
        input.extend_from_slice(std::env::consts::ARCH.as_bytes());
    }
    sha256(&input)
}

/// Domain tag of [`fingerprint_arm64_guest_view`]'s input; bump the version if the encoding
/// changes. It also keeps these digests apart from the `/proc/cpuinfo` ones older workers send.
const ARM64_GUEST_VIEW_TAG: &[u8] = b"rvisor-worker/cpu-fingerprint/arm64-guest-view/v1\0";

/// The arm64 CPU fingerprint a worker reports in [`HostProbe::cpu_feature_fingerprint`]: SHA-256
/// over `features.guest_view()`, each field little-endian in declaration order after a domain
/// tag. Takes host features or a guest view alike (`guest_view` is idempotent), so only what a
/// guest is shown counts: the [`hwcap::GUEST`](rvisor_kernel_arch::arm64::hwcap::GUEST) /
/// [`hwcap2::GUEST`](rvisor_kernel_arch::arm64::hwcap2::GUEST) bits and `DCZID_EL0` / `CTR_EL0`.
/// Pure and portable, so it is tested on every host architecture.
pub fn fingerprint_arm64_guest_view(features: &Arm64CpuFeatures) -> Digest {
    // Destructured in full so a field added to `arm64::CpuFeatures` fails to compile here
    // instead of silently staying out of the fingerprint.
    let Arm64CpuFeatures {
        hwcap,
        hwcap2,
        id_aa64isar0,
        id_aa64isar1,
        id_aa64pfr0,
        id_aa64pfr1,
        id_aa64mmfr0,
        id_aa64mmfr1,
        dczid_el0,
        ctr_el0,
    } = features.guest_view();
    let mut input = Vec::with_capacity(1 + ARM64_GUEST_VIEW_TAG.len() + 8 * 8 + 2 * 4);
    input.push(HostArch::Arm64 as u8);
    input.extend_from_slice(ARM64_GUEST_VIEW_TAG);
    for reg in [
        hwcap,
        hwcap2,
        id_aa64isar0,
        id_aa64isar1,
        id_aa64pfr0,
        id_aa64pfr1,
        id_aa64mmfr0,
        id_aa64mmfr1,
    ] {
        input.extend_from_slice(&reg.to_le_bytes());
    }
    input.extend_from_slice(&dczid_el0.to_le_bytes());
    input.extend_from_slice(&ctr_el0.to_le_bytes());
    sha256(&input)
}

/// Domain tag of [`fingerprint_x86_64_guest_view`]'s input; bump the version if the encoding
/// changes. It also keeps these digests apart from the `/proc/cpuinfo` ones older workers send.
const X86_64_GUEST_VIEW_TAG: &[u8] = b"rvisor-worker/cpu-fingerprint/x86_64-guest-view/v1\0";

/// The x86-64 CPU fingerprint a worker reports in [`HostProbe::cpu_feature_fingerprint`]: SHA-256
/// over `features.guest_view()`, each field little-endian in declaration order after a domain
/// tag. Takes host features or a guest view alike (`guest_view` is idempotent), so only what a
/// Ring-3 guest is shown counts: the [`cpuid_guest`](rvisor_kernel_arch::x86_64::cpuid_guest)
/// allowlisted CPUID leaves and `XCR0`, plus `CLFLUSH` line size and address widths.
/// Pure and portable, so it is tested on every host architecture.
pub fn fingerprint_x86_64_guest_view(features: &X86_64CpuFeatures) -> Digest {
    // Destructured in full so a field added to `x86_64::CpuFeatures` fails to compile here
    // instead of silently staying out of the fingerprint.
    let X86_64CpuFeatures {
        vendor_id,
        leaf1_ecx,
        leaf1_edx,
        leaf7_ebx,
        leaf7_ecx,
        leaf7_edx,
        leaf7_1_eax,
        ext_leaf1_ecx,
        ext_leaf1_edx,
        phys_addr_bits,
        virt_addr_bits,
        clflush_size,
        _pad,
        xcr0,
        reserved,
    } = features.guest_view();
    let mut input =
        Vec::with_capacity(1 + X86_64_GUEST_VIEW_TAG.len() + 12 + 8 * 4 + 4 + 8 + 2 * 8);
    input.push(HostArch::X86_64 as u8);
    input.extend_from_slice(X86_64_GUEST_VIEW_TAG);
    input.extend_from_slice(&vendor_id);
    for reg in [
        leaf1_ecx,
        leaf1_edx,
        leaf7_ebx,
        leaf7_ecx,
        leaf7_edx,
        leaf7_1_eax,
        ext_leaf1_ecx,
        ext_leaf1_edx,
    ] {
        input.extend_from_slice(&reg.to_le_bytes());
    }
    input.push(phys_addr_bits);
    input.push(virt_addr_bits);
    input.push(clflush_size);
    input.push(_pad);
    input.extend_from_slice(&xcr0.to_le_bytes());
    for word in reserved {
        input.extend_from_slice(&word.to_le_bytes());
    }
    sha256(&input)
}

/// Compute a fast metadata-based fingerprint for the configured warden binary
/// without reading/hashing multi-megabyte executables on the join critical path.
fn compute_warden_build_fingerprint(warden_bin: &Path) -> Digest {
    let mut input = Vec::with_capacity(128);
    input.extend_from_slice(b"rvisor-worker:");
    input.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    input.push(0);
    input.extend_from_slice(warden_bin.to_string_lossy().as_bytes());
    if let Ok(meta) = fs::metadata(warden_bin) {
        input.extend_from_slice(&meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
        {
            input.extend_from_slice(&dur.as_secs().to_le_bytes());
            input.extend_from_slice(&dur.subsec_nanos().to_le_bytes());
        }
    }
    sha256(&input)
}

/// Compute a SHA-256 digest using `ring`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

#[cfg(test)]
#[path = "probe_test.rs"]
mod tests;
