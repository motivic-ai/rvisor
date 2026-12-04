//! CLI flag parsing and validation for sandbox GPU configuration (`GpuFlags`).

use std::path::PathBuf;

use crate::abi::{DriverAbi, DriverVersion};
use crate::dxg::WinLuid;
use crate::inventory::parse_gpu_uuid;
use crate::nvidia::{GpuUuid, HostGpuConfig, MigSliceAssignment, NV_MAX_DEVICES, PciLocation};

use super::{SandboxDevices, SandboxGpus};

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

pub(super) fn parse_mig_or_gpu_uuid(s: &str) -> Option<GpuUuid> {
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
