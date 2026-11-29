//! Host GPU inventory read from procfs, sysfs and `/dev` under an injectable root.
//!
//! Formats follow the NVIDIA open kernel module (`kernel-open/nvidia/nv-procfs.c`,
//! `nv-caps.c`, `src/nvidia/arch/nvalloc/unix/src/os.c`): `/proc/driver/nvidia/version`,
//! `/proc/driver/nvidia/gpus/<bus>/information`, and the capability tree under
//! `/proc/driver/nvidia/capabilities` whose files carry `DeviceFileMinor: <n>` for
//! `/dev/nvidia-caps/nvidia-cap<n>`. WSL2's `/dev/dxg` is a misc device listed in `/proc/misc`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rvisor_protocol::{GpuClass, GpuSlotClass, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES};

use crate::nvidia::GpuUuid;
use crate::scrub::GpuSlotKey;

/// NVIDIA's fixed character major (`NV_MAJOR_DEVICE_NUMBER`).
pub const NVIDIA_MAJOR: u32 = 195;
/// Minor of `/dev/nvidiactl` (`NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE`).
pub const NVIDIA_CTL_MINOR: u32 = 255;
/// Major of misc devices such as `/dev/dxg`.
pub const MISC_MAJOR: u32 = 10;

/// A character device node the host exposes; `present` says whether `path` exists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceNode {
    pub path: PathBuf,
    pub major: u32,
    pub minor: u32,
    pub present: bool,
}

/// A capability file under `/proc/driver/nvidia/capabilities`, e.g. `gpu0/mig/gi1/ci0/access`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaCap {
    pub name: String,
    pub device: DeviceNode,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaGpu {
    /// PCI address, `dddd:bb:ss.f`.
    pub bus_location: String,
    pub model: String,
    pub uuid: Option<GpuUuid>,
    pub pci_vendor_id: Option<u16>,
    pub pci_device_id: Option<u16>,
    pub excluded: bool,
    /// `/dev/nvidia<minor>`.
    pub device: DeviceNode,
    /// Capabilities under `gpu<minor>/` (MIG GPU and compute instance access nodes).
    pub caps: Vec<NvidiaCap>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuReadError {
    /// Name of the `/proc/driver/nvidia/gpus` entry (the PCI address).
    pub bus_location: String,
    pub error: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaHost {
    pub driver_version: String,
    /// GPUs ordered by device minor.
    pub gpus: Vec<NvidiaGpu>,
    /// GPUs listed under `/proc/driver/nvidia/gpus` whose `information` could not be read
    /// (hot-unplugged, or empty when the driver could not wake the GPU); not assignable.
    pub gpu_errors: Vec<GpuReadError>,
    pub control: DeviceNode,
    pub uvm: Option<DeviceNode>,
    pub uvm_tools: Option<DeviceNode>,
    /// Capabilities not tied to one GPU (`mig/config`, `mig/monitor`, `fabric-imex-mgmt`, ...).
    pub caps: Vec<NvidiaCap>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostGpuInventory {
    pub nvidia: Option<NvidiaHost>,
    pub dxg: Option<DeviceNode>,
}

/// A slot the worker offers, with what procfs and sysfs do not say about it; the worker reads
/// that from the driver.
///
/// Naming a whole card asserts that the card is not in MIG mode. procfs cannot say: the module
/// creates `gpu<minor>/mig` for every card, and a MIG-mode card with no GPU instance yet has
/// nothing under it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuSlotDetail {
    pub host_minor: u32,
    /// GPU instance id when the slot is a MIG slice, `None` for the whole card.
    pub mig_gi_id: Option<u32>,
    pub memory_mib: u32,
    /// MIG profile such as `1g.10gb`; empty for a whole card.
    pub mig_profile: String,
}

impl NvidiaGpu {
    /// Ids of the MIG GPU instances procfs lists for this card (`gpu<minor>/mig/gi<id>/access`).
    pub fn mig_gi_ids(&self) -> Vec<u32> {
        let prefix = format!("gpu{}/mig/gi", self.device.minor);
        self.caps
            .iter()
            .filter_map(|c| {
                c.name
                    .strip_prefix(&prefix)?
                    .strip_suffix("/access")?
                    .parse()
                    .ok()
            })
            .collect()
    }
}

impl HostGpuInventory {
    /// The classes of `slots` as a worker reports them on join, in wire order.
    ///
    /// Only the slots named are reported; no slot is inferred from procfs. Every slot must be
    /// one this host can back and a join can carry, or the call fails: an unknown or excluded
    /// card, a card whose PCI ids could not be read, a whole card that has GPU instances, a
    /// GPU instance procfs does not list or that comes without a profile, a slot named twice,
    /// a string or a class count over the wire bounds. `/dev/dxg` adapters are not slots.
    /// A class carries the model of its first slot named.
    pub fn slot_classes(&self, slots: &[GpuSlotDetail]) -> io::Result<Vec<GpuSlotClass>> {
        let mut counts: BTreeMap<GpuClass, (String, u16)> = BTreeMap::new();
        for (i, slot) in slots.iter().enumerate() {
            let minor = slot.host_minor;
            let bad = |why: &str| invalid(format!("GPU slot {minor}/{:?}: {why}", slot.mig_gi_id));
            if slots[..i]
                .iter()
                .any(|s| (s.host_minor, s.mig_gi_id) == (minor, slot.mig_gi_id))
            {
                return Err(bad("named twice"));
            }
            let nv = self
                .nvidia
                .as_ref()
                .ok_or_else(|| bad("no NVIDIA driver"))?;
            let gpu = nv.gpus.iter().find(|g| g.device.minor == minor);
            let gpu = gpu.ok_or_else(|| bad("no such GPU"))?;
            if gpu.excluded {
                return Err(bad("GPU is excluded"));
            }
            let (Some(pci_vendor_id), Some(pci_device_id)) = (gpu.pci_vendor_id, gpu.pci_device_id)
            else {
                return Err(bad("PCI ids unknown"));
            };
            let gi_ids = gpu.mig_gi_ids();
            match slot.mig_gi_id {
                None if !gi_ids.is_empty() => return Err(bad("card has MIG GPU instances")),
                None if !slot.mig_profile.is_empty() => return Err(bad("profile on a whole card")),
                Some(gi) if !gi_ids.contains(&gi) => return Err(bad("no such GPU instance")),
                Some(_) if slot.mig_profile.is_empty() => return Err(bad("no MIG profile")),
                _ => {}
            }
            let class = GpuClass {
                pci_vendor_id,
                pci_device_id,
                memory_mib: slot.memory_mib,
                driver_version: nv.driver_version.clone(),
                mig_profile: slot.mig_profile.clone(),
            };
            let fits = |s: &String| s.len() <= MAX_GPU_CLASS_STRING_LEN;
            if !(fits(&gpu.model) && fits(&class.driver_version) && fits(&class.mig_profile)) {
                return Err(bad("string over MAX_GPU_CLASS_STRING_LEN"));
            }
            let (_, count) = counts
                .entry(class)
                .or_insert_with(|| (gpu.model.clone(), 0));
            *count = count.checked_add(1).ok_or_else(|| bad("too many slots"))?;
        }
        if counts.len() > MAX_GPU_SLOT_CLASSES {
            return Err(invalid(format!(
                "{} GPU slot classes, a join carries {MAX_GPU_SLOT_CLASSES}",
                counts.len()
            )));
        }
        Ok(counts
            .into_iter()
            .map(|(class, (model, count))| GpuSlotClass {
                class,
                model,
                count,
            })
            .collect())
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn node(root: &Path, dev_path: &str, major: u32, minor: u32) -> DeviceNode {
    let path = root.join(dev_path);
    DeviceNode {
        present: path.exists(),
        path,
        major,
        minor,
    }
}

/// Reads the inventory of the host whose filesystem is rooted at `root` (`/` in production).
pub fn host_gpu_inventory(root: &Path) -> io::Result<HostGpuInventory> {
    let proc_devices = read_optional(&root.join("proc/devices"))?.unwrap_or_default();
    let majors = parse_char_majors(&proc_devices);
    let misc = read_optional(&root.join("proc/misc"))?.unwrap_or_default();
    let dxg = parse_misc_minor(&misc, "dxg").map(|minor| node(root, "dev/dxg", MISC_MAJOR, minor));
    Ok(HostGpuInventory {
        nvidia: nvidia_host(root, &majors)?,
        dxg,
    })
}

fn nvidia_host(root: &Path, majors: &BTreeMap<String, u32>) -> io::Result<Option<NvidiaHost>> {
    let proc = root.join("proc/driver/nvidia");
    let Some(version) = read_optional(&proc.join("version"))? else {
        return Ok(None);
    };
    let driver_version = parse_driver_version(&version)
        .ok_or_else(|| invalid(format!("no driver version in {version:?}")))?;

    let mut caps = Vec::new();
    if let Some(&major) = majors.get("nvidia-caps") {
        let dir = proc.join("capabilities");
        collect_caps(root, &dir, &dir, major, &mut caps)?;
    }

    let mut gpus = Vec::new();
    let mut gpu_errors = Vec::new();
    let gpus_dir = proc.join("gpus");
    if gpus_dir.exists() {
        let mut dirs: Vec<PathBuf> = fs::read_dir(&gpus_dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()?;
        dirs.sort();
        for dir in dirs {
            match read_gpu(root, &dir) {
                Ok(gpu) => gpus.push(gpu),
                Err(err) => gpu_errors.push(GpuReadError {
                    bus_location: dir.file_name().unwrap_or_default().to_string_lossy().into(),
                    error: err.to_string(),
                }),
            }
        }
    }
    gpus.sort_by_key(|g| g.device.minor);
    for gpu in &mut gpus {
        let prefix = format!("gpu{}/", gpu.device.minor);
        let (mine, rest) = caps.into_iter().partition(|c| c.name.starts_with(&prefix));
        gpu.caps = mine;
        caps = rest;
    }

    let uvm_major = majors.get("nvidia-uvm").copied();
    Ok(Some(NvidiaHost {
        driver_version,
        gpus,
        gpu_errors,
        control: node(root, "dev/nvidiactl", NVIDIA_MAJOR, NVIDIA_CTL_MINOR),
        uvm: uvm_major.map(|m| node(root, "dev/nvidia-uvm", m, 0)),
        uvm_tools: uvm_major.map(|m| node(root, "dev/nvidia-uvm-tools", m, 1)),
        caps,
    }))
}

impl NvidiaHost {
    /// Device nodes a broker serving `slots` needs: `nvidiactl`, `nvidia-uvm`, each slot's
    /// `/dev/nvidia<minor>`, and for MIG slots the GPU and compute instance access nodes.
    pub fn broker_nodes(&self, slots: &[GpuSlotKey]) -> io::Result<Vec<DeviceNode>> {
        let mut nodes = vec![self.control.clone()];
        nodes.extend(self.uvm.clone());
        for slot in slots {
            let gpu = self
                .gpus
                .iter()
                .find(|g| g.device.minor == slot.host_minor)
                .ok_or_else(|| invalid(format!("no GPU with minor {}", slot.host_minor)))?;
            if gpu.excluded {
                return Err(invalid(format!("GPU {} is excluded", gpu.bus_location)));
            }
            push_unique(&mut nodes, &gpu.device);
            let Some(gi) = slot.mig_gi_id else {
                continue;
            };
            let mut names = vec![format!("gpu{}/mig/gi{gi}/access", slot.host_minor)];
            if let Some(ci) = slot.mig_ci_id {
                names.push(format!("gpu{}/mig/gi{gi}/ci{ci}/access", slot.host_minor));
            }
            for name in names {
                let cap = gpu
                    .caps
                    .iter()
                    .find(|c| c.name == name)
                    .ok_or_else(|| invalid(format!("no capability {name}")))?;
                push_unique(&mut nodes, &cap.device);
            }
        }
        Ok(nodes)
    }
}

fn push_unique(nodes: &mut Vec<DeviceNode>, node: &DeviceNode) {
    if !nodes.contains(node) {
        nodes.push(node.clone());
    }
}

fn read_gpu(root: &Path, dir: &Path) -> io::Result<NvidiaGpu> {
    let info = fs::read_to_string(dir.join("information"))?;
    let mut gpu = parse_gpu_information(root, &info)?;
    let pci = root.join("sys/bus/pci/devices").join(&gpu.bus_location);
    gpu.pci_vendor_id = read_pci_id(&pci.join("vendor"))?;
    gpu.pci_device_id = read_pci_id(&pci.join("device"))?;
    Ok(gpu)
}

fn collect_caps(
    root: &Path,
    base: &Path,
    dir: &Path,
    major: u32,
    out: &mut Vec<NvidiaCap>,
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let mut paths: Vec<PathBuf> = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_caps(root, base, &path, major, out)?;
            continue;
        }
        let text = fs::read_to_string(&path)?;
        let Some(minor) = field(&text, "DeviceFileMinor").and_then(|v| v.parse().ok()) else {
            continue;
        };
        let name = path
            .strip_prefix(base)
            .map_err(|_| invalid(format!("{} outside {}", path.display(), base.display())))?
            .to_string_lossy()
            .into_owned();
        out.push(NvidiaCap {
            name,
            device: node(
                root,
                &format!("dev/nvidia-caps/nvidia-cap{minor}"),
                major,
                minor,
            ),
        });
    }
    Ok(())
}

fn read_pci_id(path: &Path) -> io::Result<Option<u16>> {
    Ok(read_optional(path)?
        .and_then(|t| u16::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok()))
}

/// Value of the first `key: value` line, trimmed (NVIDIA pads with tabs and spaces).
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// Parses the character section of `/proc/devices` into `name -> major`.
pub fn parse_char_majors(text: &str) -> BTreeMap<String, u32> {
    let mut majors = BTreeMap::new();
    for line in text
        .lines()
        .skip_while(|l| !l.starts_with("Character devices:"))
        .skip(1)
    {
        let mut words = line.split_whitespace();
        let (Some(major), Some(name)) = (words.next(), words.next()) else {
            break;
        };
        if let Ok(major) = major.parse() {
            majors.entry(name.to_owned()).or_insert(major);
        }
    }
    majors
}

/// Minor of misc device `name` from `/proc/misc` (`"%3i %s\n"` lines).
pub fn parse_misc_minor(text: &str, name: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let minor = words.next()?.parse().ok()?;
        (words.next() == Some(name)).then_some(minor)
    })
}

/// Driver version (`580.105.08`) from `/proc/driver/nvidia/version`'s `NVRM version:` line.
pub fn parse_driver_version(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.strip_prefix("NVRM version:"))?;
    line.split_whitespace()
        .find(|w| {
            w.contains('.')
                && w.starts_with(|c: char| c.is_ascii_digit())
                && w.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map(str::to_owned)
}

/// Parses `GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub fn parse_gpu_uuid(text: &str) -> Option<GpuUuid> {
    let hex: Vec<u8> = text
        .strip_prefix("GPU-")?
        .bytes()
        .filter(|&b| b != b'-')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (i, pair) in hex.chunks(2).enumerate() {
        bytes[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(GpuUuid(bytes))
}

fn parse_gpu_information(root: &Path, text: &str) -> io::Result<NvidiaGpu> {
    let need =
        |key: &str| field(text, key).ok_or_else(|| invalid(format!("no `{key}` in {text:?}")));
    let minor: u32 = need("Device Minor")?
        .parse()
        .map_err(|_| invalid(format!("bad `Device Minor` in {text:?}")))?;
    Ok(NvidiaGpu {
        bus_location: need("Bus Location")?.to_owned(),
        model: need("Model")?.to_owned(),
        uuid: field(text, "GPU UUID").and_then(parse_gpu_uuid),
        pci_vendor_id: None,
        pci_device_id: None,
        excluded: field(text, "GPU Excluded") == Some("Yes"),
        device: node(root, &format!("dev/nvidia{minor}"), NVIDIA_MAJOR, minor),
        caps: Vec::new(),
    })
}
