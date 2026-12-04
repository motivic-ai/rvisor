//! Host hardware and init-system detection for `rvisor worker join`.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::release::normalize_arch;

/// Detected host hardware and init-system capabilities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostHardwareProbe {
    pub arch: String,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub has_kvm: bool,
    pub gpu_count: u32,
    pub has_systemd: bool,
}

impl HostHardwareProbe {
    /// Probe the local machine for architecture, CPU cores, RAM, KVM, GPUs, and systemd.
    pub fn detect() -> Self {
        let arch = normalize_arch(std::env::consts::ARCH)
            .unwrap_or("x86_64")
            .to_owned();
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            .unwrap_or(1);
        let ram_mib = detect_ram_mib();
        let has_kvm = Path::new("/dev/kvm").exists();
        let gpu_count = detect_nvidia_gpu_count();
        let has_systemd = Path::new("/run/systemd/system").is_dir();
        Self {
            arch,
            cpu_cores,
            ram_mib,
            has_kvm,
            gpu_count,
            has_systemd,
        }
    }
}

/// Parse `MemTotal:` from Linux `/proc/meminfo` content into MiB.
pub fn parse_proc_meminfo_mib(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

/// Count NVIDIA GPUs from `nvidia-smi -L` output lines (`GPU 0: ...`).
pub fn parse_nvidia_smi_list(output: &str) -> u32 {
    output
        .lines()
        .filter(|line| line.trim_start().starts_with("GPU "))
        .count() as u32
}

fn detect_ram_mib() -> u64 {
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo")
        && let Some(mib) = parse_proc_meminfo_mib(&meminfo)
    {
        return mib;
    }
    0
}

fn detect_nvidia_gpu_count() -> u32 {
    let mut dev_count = 0u32;
    for idx in 0..32u32 {
        if Path::new(&format!("/dev/nvidia{idx}")).exists() {
            dev_count += 1;
        }
    }
    if dev_count > 0 {
        return dev_count;
    }
    if let Ok(out) = Command::new("nvidia-smi").arg("-L").output()
        && out.status.success()
    {
        return parse_nvidia_smi_list(&String::from_utf8_lossy(&out.stdout));
    }
    0
}
