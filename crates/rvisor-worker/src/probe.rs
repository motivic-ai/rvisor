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
    Digest, GpuSlotClass, HostArch, HostProbe, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES,
};
use rvisor_warden_gpu::inventory::{GpuSlotDetail, HostGpuInventory, host_gpu_inventory};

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
    probe_with_gpus(opts, gpu_count, gpu_classes)
}

pub(crate) fn probe_with_gpus(
    opts: &ProbeOptions,
    gpu_count: u16,
    gpu_classes: Vec<GpuSlotClass>,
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
        gpu_classes,
    }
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

/// Minimal pure-Rust SHA-256 (FIPS 180-4) with zero unsafe code or external dependencies.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_helpers() {
        assert_eq!(
            parse_meminfo_line_mib("MemTotal:       82356304 kB\n"),
            Some(80_426)
        );
        assert_eq!(parse_meminfo_line_mib("MemFree:        1000 kB\n"), None);
        assert_eq!(
            parse_kernel_version("6.6.87.2-microsoft-standard-WSL2\n"),
            (6, 6)
        );
        assert_eq!(parse_kernel_version("6.12-rc1"), (6, 12));
    }

    #[test]
    fn sha256_matches_nist_abc_vector() {
        let digest = sha256(b"abc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(digest, expected);
    }

    #[test]
    fn parse_auxv_and_maps_helpers() {
        let mut auxv = Vec::new();
        for (k, v) in [(3usize, 0x4000usize), (6usize, 4096usize), (0usize, 0usize)] {
            auxv.extend_from_slice(&k.to_ne_bytes());
            auxv.extend_from_slice(&v.to_ne_bytes());
        }
        assert_eq!(parse_auxv_pagesize(&auxv), Some(4096));

        let mut auxv_64k = Vec::new();
        for (k, v) in [(6usize, 65_536usize), (0usize, 0usize)] {
            auxv_64k.extend_from_slice(&k.to_ne_bytes());
            auxv_64k.extend_from_slice(&v.to_ne_bytes());
        }
        assert_eq!(parse_auxv_pagesize(&auxv_64k), Some(65_536));
        assert_eq!(parse_auxv_pagesize(&[]), None);

        assert_eq!(
            parse_maps_stack_va_bits(
                "7ffe6ac90000-7ffe6acb1000 rw-p 00000000 00:00 0          [stack]\n"
            ),
            Some(47)
        );
        assert_eq!(
            parse_maps_stack_va_bits(
                "ffffe1000000-ffffe1021000 rw-p 00000000 00:00 0          [stack]\n"
            ),
            Some(48)
        );
        assert_eq!(
            parse_maps_stack_va_bits(
                "007fe1000000-007fe1021000 rw-p 00000000 00:00 0          [stack]\n"
            ),
            Some(39)
        );
        assert_eq!(parse_maps_stack_va_bits("00400000-00401000 r-xp 0\n"), None);
    }

    #[test]
    fn host_probe_returns_nonzero_resources() {
        let probe = probe_host(&ProbeOptions {
            reclaimable: true,
            reclaim_notice_ms: 120_000,
            warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
        });
        assert!(probe.total_cpu_millis >= 1000);
        assert!(probe.total_memory_mib > 0);
        assert!(probe.page_size_bytes.is_power_of_two() && probe.page_size_bytes >= 4096);
        assert!((39..=57).contains(&probe.user_va_bits));
        assert!(probe.reclaimable);
        assert_eq!(probe.reclaim_notice_ms, 120_000);
        assert_ne!(probe.cpu_feature_fingerprint, [0u8; 32]);
        assert_ne!(probe.warden_build_digest, [0u8; 32]);
    }

    use rvisor_kernel_arch::arm64::{hwcap, hwcap2};
    use rvisor_kernel_arch::x86_64::cpuid_guest;

    /// A Neoverse-N1-like host as `host_cpu_features()` would describe it (ID registers read
    /// through `HWCAP_CPUID`), with `DCZID_EL0` = 64-byte blocks and a typical `CTR_EL0`.
    fn n1_like_host() -> Arm64CpuFeatures {
        Arm64CpuFeatures {
            hwcap: hwcap::FP
                | hwcap::ASIMD
                | hwcap::EVTSTRM
                | hwcap::AES
                | hwcap::PMULL
                | hwcap::SHA1
                | hwcap::SHA2
                | hwcap::CRC32
                | hwcap::ATOMICS
                | hwcap::FPHP
                | hwcap::ASIMDHP
                | hwcap::CPUID
                | hwcap::ASIMDRDM
                | hwcap::LRCPC
                | hwcap::DCPOP
                | hwcap::ASIMDDP
                | hwcap::SSBS,
            hwcap2: 0,
            id_aa64isar0: 0x0000_1000_1021_1120,
            id_aa64isar1: 0x0000_0000_0010_0001,
            id_aa64pfr0: 0x1100_0000_1011_1111,
            id_aa64pfr1: 0x0000_0000_0000_0010,
            id_aa64mmfr0: 0x0000_0000_0010_1125,
            id_aa64mmfr1: 0x0000_0000_1012_1122,
            dczid_el0: 0x4,
            ctr_el0: 0x8444_c004,
        }
    }

    #[test]
    fn arm64_fingerprint_ignores_features_hidden_from_guests() {
        let base = n1_like_host();
        let want = fingerprint_arm64_guest_view(&base);
        let hidden_hwcap = [
            hwcap::SVE,
            hwcap::PACA,
            hwcap::PACG,
            hwcap::CPUID,
            hwcap::SSBS,
            hwcap::SB,
        ];
        let hidden_hwcap2 = [
            hwcap2::SVE2,
            hwcap2::RNG,
            hwcap2::BTI,
            hwcap2::MTE,
            hwcap2::SME,
            hwcap2::MOPS,
        ];
        for bit in hidden_hwcap {
            let host = Arm64CpuFeatures {
                hwcap: base.hwcap ^ bit,
                ..base
            };
            assert_eq!(fingerprint_arm64_guest_view(&host), want, "hwcap {bit:#x}");
        }
        for bit in hidden_hwcap2 {
            let host = Arm64CpuFeatures {
                hwcap2: base.hwcap2 ^ bit,
                ..base
            };
            assert_eq!(fingerprint_arm64_guest_view(&host), want, "hwcap2 {bit:#x}");
        }
        // Every hidden feature at once (a Neoverse-V1-like host with SVE, PAC, BTI, RNG), and ID
        // registers that differ (a guest is never told it may read them).
        let v1_like = Arm64CpuFeatures {
            hwcap: base.hwcap | !hwcap::GUEST,
            hwcap2: base.hwcap2 | !hwcap2::GUEST,
            id_aa64isar0: 0x0221_1000_1021_1120,
            id_aa64isar1: 0x0000_0011_0021_1111,
            id_aa64pfr0: 0x1101_0001_1011_1111,
            id_aa64pfr1: 0x0000_0000_0000_0021,
            id_aa64mmfr0: 0x0000_0000_0010_1125,
            id_aa64mmfr1: 0x0000_0000_1031_2122,
            ..base
        };
        assert_eq!(fingerprint_arm64_guest_view(&v1_like), want);
        // Host features and the guest view of them fingerprint the same.
        assert_eq!(fingerprint_arm64_guest_view(&base.guest_view()), want);
    }

    #[test]
    fn arm64_fingerprint_tracks_everything_a_guest_is_shown() {
        let base = n1_like_host();
        let variants = [
            base,
            // `dc zva` block size 128 bytes instead of 64 (glibc caches it for `memset`).
            Arm64CpuFeatures {
                dczid_el0: 0x5,
                ..base
            },
            // `dc zva` prohibited.
            Arm64CpuFeatures {
                dczid_el0: 0x14,
                ..base
            },
            // Different cache-line sizes (libgcc caches them).
            Arm64CpuFeatures {
                ctr_el0: 0x8444_8004,
                ..base
            },
            // A shown hwcap bit missing (LSE atomics).
            Arm64CpuFeatures {
                hwcap: base.hwcap & !hwcap::ATOMICS,
                ..base
            },
            // A shown hwcap bit added (SHA-512).
            Arm64CpuFeatures {
                hwcap: base.hwcap | hwcap::SHA512,
                ..base
            },
            // A shown hwcap2 bit added (BF16).
            Arm64CpuFeatures {
                hwcap2: base.hwcap2 | hwcap2::BF16,
                ..base
            },
        ];
        let digests: Vec<Digest> = variants.iter().map(fingerprint_arm64_guest_view).collect();
        for i in 0..digests.len() {
            for j in i + 1..digests.len() {
                assert_ne!(digests[i], digests[j], "variants {i} and {j} collide");
            }
        }
    }

    /// Pins the byte encoding (tag, little-endian fields in declaration order): the digest is
    /// the same on every host, whatever its endianness. Expected value computed independently
    /// (Python `hashlib.sha256`).
    #[test]
    fn arm64_fingerprint_encoding_is_pinned() {
        let digest = fingerprint_arm64_guest_view(&n1_like_host());
        assert_eq!(digest, ARM64_N1_LIKE_DIGEST);
    }

    const ARM64_N1_LIKE_DIGEST: Digest = [
        0x00, 0xf7, 0xec, 0xbb, 0xf4, 0x89, 0x5e, 0xbc, 0x1e, 0x9b, 0xf7, 0x0a, 0x62, 0x8e, 0x63,
        0xa1, 0x6f, 0x3b, 0x91, 0x7f, 0xbd, 0xf8, 0x51, 0xcd, 0xf9, 0x06, 0x9e, 0x84, 0x31, 0x62,
        0xa2, 0x15,
    ];

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    #[test]
    fn arm64_probe_reports_the_guest_view_fingerprint() {
        let info = rvisor_kernel_platform::arm64_host_info();
        let probe = probe_host(&ProbeOptions {
            reclaimable: false,
            reclaim_notice_ms: 0,
            warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
        });
        assert_eq!(probe.page_size_bytes, info.page_size_bytes);
        assert_eq!(
            probe.cpu_feature_fingerprint,
            fingerprint_arm64_guest_view(&info.guest_view)
        );
    }

    /// A Skylake-like x86-64 host as `host_cpu_features()` would describe it, with AVX2 +
    /// XSAVE/OSXSAVE + 64-byte `CLFLUSH` line + 46-bit physical / 48-bit virtual addresses and
    /// typical host-only privileged/hypervisor bits set.
    fn skylake_like_host() -> X86_64CpuFeatures {
        X86_64CpuFeatures {
            vendor_id: *b"GenuineIntel",
            leaf1_ecx: cpuid_guest::LEAF1_ECX | (1 << 5) | (1 << 21) | (1 << 31),
            leaf1_edx: cpuid_guest::LEAF1_EDX | (1 << 9) | (1 << 12) | (1 << 16),
            leaf7_ebx: (1 << 0)
                | (1 << 3)
                | (1 << 5)
                | (1 << 8)
                | (1 << 9)
                | (1 << 18)
                | (1 << 19)
                | (1 << 23)
                | (1 << 7)
                | (1 << 10)
                | (1 << 20),
            leaf7_ecx: (1 << 2) | (1 << 3) | (1 << 4),
            leaf7_edx: (1 << 10) | (1 << 26),
            leaf7_1_eax: 1 << 21,
            ext_leaf1_ecx: (1 << 0) | (1 << 5) | (1 << 8) | (1 << 2),
            ext_leaf1_edx: cpuid_guest::EXT_LEAF1_EDX | (1 << 26),
            phys_addr_bits: 46,
            virt_addr_bits: 48,
            clflush_size: 8,
            _pad: 0,
            xcr0: 0x7 | (1 << 9),
            reserved: [0; 2],
        }
    }

    #[test]
    fn x86_64_fingerprint_ignores_features_hidden_from_guests() {
        let base = skylake_like_host();
        let want = fingerprint_x86_64_guest_view(&base);
        assert_ne!(want, [0u8; 32]);
        assert_eq!(fingerprint_x86_64_guest_view(&base), want);

        // Individual hidden bits across every leaf and XCR0.
        for bit in [1u32 << 5, 1 << 6, 1 << 21, 1 << 31] {
            let host = X86_64CpuFeatures {
                leaf1_ecx: base.leaf1_ecx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf1_ecx {bit:#x}"
            );
        }
        for bit in [1u32 << 9, 1 << 12, 1 << 16] {
            let host = X86_64CpuFeatures {
                leaf1_edx: base.leaf1_edx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf1_edx {bit:#x}"
            );
        }
        for bit in [1u32 << 2, 1 << 7, 1 << 10, 1 << 20] {
            let host = X86_64CpuFeatures {
                leaf7_ebx: base.leaf7_ebx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf7_ebx {bit:#x}"
            );
        }
        for bit in [1u32 << 2, 1 << 3, 1 << 4, 1 << 16] {
            let host = X86_64CpuFeatures {
                leaf7_ecx: base.leaf7_ecx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf7_ecx {bit:#x}"
            );
        }
        for bit in [1u32 << 10, 1 << 24, 1 << 26] {
            let host = X86_64CpuFeatures {
                leaf7_edx: base.leaf7_edx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf7_edx {bit:#x}"
            );
        }
        for bit in [1u32 << 21, 1 << 31] {
            let host = X86_64CpuFeatures {
                leaf7_1_eax: base.leaf7_1_eax ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "leaf7_1_eax {bit:#x}"
            );
        }
        for bit in [1u32 << 2, 1 << 12] {
            let host = X86_64CpuFeatures {
                ext_leaf1_ecx: base.ext_leaf1_ecx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "ext_leaf1_ecx {bit:#x}"
            );
        }
        for bit in [1u32 << 26, 1 << 30] {
            let host = X86_64CpuFeatures {
                ext_leaf1_edx: base.ext_leaf1_edx ^ bit,
                ..base
            };
            assert_eq!(
                fingerprint_x86_64_guest_view(&host),
                want,
                "ext_leaf1_edx {bit:#x}"
            );
        }
        for bit in [1u64 << 9, 1 << 18] {
            let host = X86_64CpuFeatures {
                xcr0: base.xcr0 ^ bit,
                ..base
            };
            assert_eq!(fingerprint_x86_64_guest_view(&host), want, "xcr0 {bit:#x}");
        }

        // Every hidden bit at once, plus different vendor string, _pad, and reserved words.
        let amd_with_all_hidden = X86_64CpuFeatures {
            vendor_id: *b"AuthenticAMD",
            leaf1_ecx: base.leaf1_ecx | !cpuid_guest::LEAF1_ECX,
            leaf1_edx: base.leaf1_edx | !cpuid_guest::LEAF1_EDX,
            leaf7_ebx: base.leaf7_ebx | !cpuid_guest::LEAF7_EBX,
            leaf7_ecx: base.leaf7_ecx | !cpuid_guest::LEAF7_ECX,
            leaf7_edx: base.leaf7_edx | !cpuid_guest::LEAF7_EDX,
            leaf7_1_eax: base.leaf7_1_eax | !cpuid_guest::LEAF7_1_EAX,
            ext_leaf1_ecx: base.ext_leaf1_ecx | !cpuid_guest::EXT_LEAF1_ECX,
            ext_leaf1_edx: base.ext_leaf1_edx | !cpuid_guest::EXT_LEAF1_EDX,
            _pad: 0xff,
            xcr0: base.xcr0 | !cpuid_guest::XCR0,
            reserved: [0xdead_beef, 0xcafe_babe],
            ..base
        };
        assert_eq!(fingerprint_x86_64_guest_view(&amd_with_all_hidden), want);
        // Host features and the guest view of them fingerprint the same.
        assert_eq!(fingerprint_x86_64_guest_view(&base.guest_view()), want);
    }

    #[test]
    fn x86_64_fingerprint_tracks_everything_a_guest_is_shown() {
        let base = skylake_like_host();
        let variants = [
            base,
            // SSE4.2 removed.
            X86_64CpuFeatures {
                leaf1_ecx: base.leaf1_ecx & !(1 << 20),
                ..base
            },
            // AVX removed (also clears AVX-dependent bits and XCR0.YMM).
            X86_64CpuFeatures {
                leaf1_ecx: base.leaf1_ecx & !cpuid_guest::LEAF1_ECX_AVX,
                ..base
            },
            // AVX2 removed.
            X86_64CpuFeatures {
                leaf7_ebx: base.leaf7_ebx & !(1 << 5),
                ..base
            },
            // OSXSAVE removed (clears XCR0 and AVX/AVX-512 bits).
            X86_64CpuFeatures {
                leaf1_ecx: base.leaf1_ecx & !cpuid_guest::LEAF1_ECX_OSXSAVE,
                ..base
            },
            // AVX-512F + AVX-512 XCR0 components added.
            X86_64CpuFeatures {
                leaf7_ebx: base.leaf7_ebx | (1 << 16),
                xcr0: base.xcr0 | (1 << 5) | (1 << 6) | (1 << 7),
                ..base
            },
            // VAES added in leaf 7 ECX.
            X86_64CpuFeatures {
                leaf7_ecx: base.leaf7_ecx | (1 << 9),
                ..base
            },
            // RDTSCP removed in extended leaf 1 EDX.
            X86_64CpuFeatures {
                ext_leaf1_edx: base.ext_leaf1_edx & !(1 << 27),
                ..base
            },
            // Different CLFLUSH line size (128 bytes instead of 64).
            X86_64CpuFeatures {
                clflush_size: 16,
                ..base
            },
            // Different physical address width.
            X86_64CpuFeatures {
                phys_addr_bits: 48,
                ..base
            },
            // Different virtual address width (5-level paging).
            X86_64CpuFeatures {
                virt_addr_bits: 57,
                ..base
            },
        ];
        let digests: Vec<Digest> = variants.iter().map(fingerprint_x86_64_guest_view).collect();
        for i in 0..digests.len() {
            assert_ne!(digests[i], [0u8; 32]);
            for j in i + 1..digests.len() {
                assert_ne!(digests[i], digests[j], "variants {i} and {j} collide");
            }
        }
    }

    /// Pins the byte encoding (tag, little-endian fields in declaration order): the digest is
    /// the same on every host, whatever its endianness. Expected value computed independently
    /// (Python `hashlib.sha256`).
    #[test]
    fn x86_64_fingerprint_encoding_is_pinned() {
        let digest = fingerprint_x86_64_guest_view(&skylake_like_host());
        assert_eq!(digest, X86_64_SKYLAKE_LIKE_DIGEST);
    }

    const X86_64_SKYLAKE_LIKE_DIGEST: Digest = [
        0xed, 0xf1, 0xdd, 0xf0, 0x31, 0xaf, 0xc8, 0x2c, 0x3d, 0x98, 0xbe, 0xa7, 0x1f, 0xe2, 0x3e,
        0x70, 0xc2, 0xfc, 0x96, 0xe5, 0xfc, 0xbb, 0x77, 0xf2, 0x64, 0x3d, 0xce, 0xa8, 0x78, 0x91,
        0xd6, 0xc6,
    ];

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn x86_64_probe_reports_the_guest_view_fingerprint() {
        let info = rvisor_kernel_platform::x86_64_host_info();
        let probe = probe_host(&ProbeOptions {
            reclaimable: false,
            reclaim_notice_ms: 0,
            warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
        });
        assert_eq!(probe.page_size_bytes, info.page_size_bytes);
        assert_ne!(probe.cpu_feature_fingerprint, [0u8; 32]);
        assert_eq!(
            probe.cpu_feature_fingerprint,
            fingerprint_x86_64_guest_view(&info.guest_view)
        );
    }

    #[test]
    fn probe_gpu_classes_returns_empty_for_non_gpu_root() {
        let missing =
            std::env::temp_dir().join(format!("rvisor-probe-nonexistent-{}", std::process::id()));
        assert!(probe_gpu_classes_from_root(&missing).is_empty());
        assert!(probe_gpu_classes_from_inventory(&HostGpuInventory::default()).is_empty());
    }

    #[test]
    fn probe_gpu_classes_populates_whole_and_mig_slots_from_synthetic_sysfs() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-probe-gpu-classes-{}-{seq}",
            std::process::id()
        ));
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        write(
            "proc/devices",
            "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
        );
        write(
            "proc/driver/nvidia/version",
            "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
        );
        write(
            "proc/driver/nvidia/gpus/0000:01:00.0/information",
            "Model: \t\t NVIDIA H100 80GB HBM3\n\
             GPU UUID: \t GPU-11111111-2222-3333-4444-555555555555\n\
             Bus Location: \t 0000:01:00.0\n\
             Device Minor: \t 0\n\
             GPU Excluded: \t No\n",
        );
        write("sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
        write("sys/bus/pci/devices/0000:01:00.0/device", "0x2330\n");

        write(
            "proc/driver/nvidia/gpus/0000:02:00.0/information",
            "Model: \t\t NVIDIA A100-SXM4-80GB\n\
             GPU UUID: \t GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n\
             Bus Location: \t 0000:02:00.0\n\
             Device Minor: \t 1\n\
             GPU Excluded: \t No\n",
        );
        write("sys/bus/pci/devices/0000:02:00.0/vendor", "0x10de\n");
        write("sys/bus/pci/devices/0000:02:00.0/device", "0x20b2\n");
        write(
            "proc/driver/nvidia/capabilities/gpu1/mig/gi1/access",
            "DeviceFileMinor: 12\n",
        );
        write(
            "proc/driver/nvidia/capabilities/gpu1/mig/gi1/ci0/access",
            "DeviceFileMinor: 13\n",
        );
        write(
            "proc/driver/nvidia/capabilities/gpu1/mig/gi2/access",
            "DeviceFileMinor: 14\n",
        );
        write(
            "proc/driver/nvidia/capabilities/gpu1/mig/gi2/ci0/access",
            "DeviceFileMinor: 15\n",
        );

        let classes = probe_gpu_classes_from_root(&root);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(
            classes.len(),
            2,
            "expected 1 whole GPU class + 1 MIG class: {classes:?}"
        );
        let mig = classes
            .iter()
            .find(|c| c.class.pci_device_id == 0x20b2)
            .expect("MIG A100 class");
        assert_eq!(mig.count, 2);
        assert!(!mig.class.mig_profile.is_empty());
        assert_eq!(mig.class.driver_version, "580.105.08");
        assert_eq!(mig.model, "NVIDIA A100-SXM4-80GB");

        let whole = classes
            .iter()
            .find(|c| c.class.pci_device_id == 0x2330)
            .expect("whole H100 class");
        assert_eq!(whole.count, 1);
        assert!(whole.class.mig_profile.is_empty());
        assert_eq!(whole.class.driver_version, "580.105.08");
        assert_eq!(whole.model, "NVIDIA H100 80GB HBM3");
    }
}
