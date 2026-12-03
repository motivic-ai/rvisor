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

#[cfg(target_os = "linux")]
use rvisor_warden_gpuio::nv_query::{MigMode, QueriedNvidiaGpu};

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

/// An assignable MIG GPU Instance / Compute Instance slot discovered from capability files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigSlot {
    pub gi_id: u32,
    pub ci_id: u32,
    pub gi_cap: DeviceNode,
    pub ci_cap: DeviceNode,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaGpu {
    /// PCI address, `dddd:bb:ss.f`.
    pub bus_location: String,
    pub model: String,
    pub uuid: Option<GpuUuid>,
    pub pci_vendor_id: Option<u16>,
    pub pci_device_id: Option<u16>,
    pub pci_subsystem_vendor_id: Option<u16>,
    pub pci_subsystem_device_id: Option<u16>,
    /// Total framebuffer memory in bytes; populated by [`NvidiaHost::populate_driver_details`].
    pub vram_bytes: Option<u64>,
    /// NVIDIA RM `gpu_id`; populated by [`NvidiaHost::populate_driver_details`].
    pub rm_gpu_id: Option<u32>,
    pub excluded: bool,
    /// `/dev/nvidia<minor>`.
    pub device: DeviceNode,
    /// Capabilities under `gpu<minor>/` (MIG GPU and compute instance access nodes).
    pub caps: Vec<NvidiaCap>,
    /// Assignable MIG slices parsed deterministically from `caps`, sorted by `(gi_id, ci_id)`.
    pub mig_slots: Vec<MigSlot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuReadError {
    /// Name of the `/proc/driver/nvidia/gpus` entry (the PCI address).
    pub bus_location: String,
    pub error: String,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq)]
struct DriverCardDetails {
    mig_mode: Option<MigMode>,
    /// The driver's card at this minor has another PCI address or UUID than procfs gives.
    mismatch: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaHost {
    #[cfg(target_os = "linux")]
    driver_details: BTreeMap<u32, DriverCardDetails>,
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
        let (mine, rest): (Vec<_>, Vec<_>) =
            caps.into_iter().partition(|c| c.name.starts_with(&prefix));
        gpu.caps = mine;
        gpu.mig_slots = parse_mig_slots(gpu.device.minor, &gpu.caps);
        caps = rest;
    }

    let uvm_major = majors.get("nvidia-uvm").copied();
    Ok(Some(NvidiaHost {
        #[cfg(target_os = "linux")]
        driver_details: BTreeMap::new(),
        driver_version,
        gpus,
        gpu_errors,
        control: node(root, "dev/nvidiactl", NVIDIA_MAJOR, NVIDIA_CTL_MINOR),
        uvm: uvm_major.map(|m| node(root, "dev/nvidia-uvm", m, 0)),
        uvm_tools: uvm_major.map(|m| node(root, "dev/nvidia-uvm-tools", m, 1)),
        caps,
    }))
}

impl NvidiaGpu {
    /// Returns `true` if any MIG GPU-instance or compute-instance capability node
    /// (`gpu<minor>/mig/gi*`) is present for this GPU, even if incomplete (e.g. a GI
    /// without a CI, or an orphan CI cap).
    pub fn has_mig_instance_caps(&self) -> bool {
        let prefix = format!("gpu{}/mig/gi", self.device.minor);
        self.caps.iter().any(|c| c.name.starts_with(&prefix))
    }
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

    /// Returns all schedulable GPU or MIG slots on this host in deterministic order.
    ///
    /// Excluded GPUs, GPUs without a readable procfs UUID, and GPUs whose minor the driver's
    /// last query gave another PCI address or UUID are skipped.
    /// For each remaining GPU:
    /// - If complete MIG slots (both GI and CI access capabilities) are present, one
    ///   [`GpuSlotKey`] is emitted per [`MigSlot`].
    /// - If MIG instance capabilities (`gpu<minor>/mig/gi*`) exist without any complete
    ///   GI+CI pair (e.g., a GI without a CI or orphan CI caps), zero slots are emitted
    ///   (fail-closed; never falls back to a whole-GPU slot).
    /// - Otherwise one whole-GPU [`GpuSlotKey`] is emitted unless MIG is enabled or changing.
    ///
    /// A remaining GPU whose mode the last driver query did not read keeps the capability
    /// rules alone.
    pub fn assignable_slots(&self) -> Vec<GpuSlotKey> {
        let mut slots = Vec::new();
        for gpu in &self.gpus {
            if gpu.excluded {
                continue;
            }
            let Some(uuid) = gpu.uuid else {
                continue;
            };
            #[cfg(target_os = "linux")]
            if let Some(details) = self.driver_details.get(&gpu.device.minor)
                && (details.mismatch
                    || (gpu.mig_slots.is_empty()
                        && matches!(
                            details.mig_mode,
                            Some(
                                MigMode::Enabled | MigMode::EnablePending | MigMode::DisablePending
                            )
                        )))
            {
                continue;
            }
            if !gpu.mig_slots.is_empty() {
                for mig in &gpu.mig_slots {
                    slots.push(GpuSlotKey::mig_slice(
                        gpu.device.minor,
                        uuid,
                        mig.gi_id,
                        mig.ci_id,
                    ));
                }
            } else if !gpu.has_mig_instance_caps() {
                slots.push(GpuSlotKey::whole_gpu(gpu.device.minor, uuid));
            }
        }
        slots
    }

    /// Enriches discovered GPUs with the RM id, VRAM, UUID check and MIG mode by querying
    /// `/dev/nvidiactl` and `/dev/nvidia<minor>` on Linux.
    ///
    /// Returns the number of GPUs matched from `NV_ESC_CARD_INFO`. If `/dev/nvidiactl`
    /// is absent or inaccessible (`NotFound` / `PermissionDenied`), or on non-Linux hosts,
    /// returns `Ok(0)` cleanly; other I/O errors (such as `ENOTTY` on a non-device file)
    /// are returned as `Err` so callers can treat driver enrichment as non-fatal if desired.
    ///
    /// A query that runs replaces what the one before recorded for [`Self::assignable_slots`];
    /// one that does not run (`Ok(0)` for a missing node, or `Err`) leaves it.
    ///
    /// Note: on hosts without persistence mode enabled, opening each `/dev/nvidia<minor>`
    /// triggers a full GPU initialization and teardown (seconds per GPU on GSP cards).
    /// Call once at startup or on topology change, not in a tight polling loop.
    #[cfg(target_os = "linux")]
    pub fn populate_driver_details(&mut self) -> io::Result<usize> {
        self.populate_driver_details_with(rvisor_warden_gpuio::nv_query::query_nvidia_gpus)
    }

    /// [`Self::populate_driver_details`] with the driver query supplied by the caller: `query`
    /// is called once with the directory of the control node (`/dev` when its path names no
    /// directory), and what it returns is treated as the driver's answer, errors included. For
    /// a caller's test on a host without a driver.
    #[cfg(target_os = "linux")]
    pub fn populate_driver_details_with(
        &mut self,
        query: impl FnOnce(&Path) -> io::Result<Vec<QueriedNvidiaGpu>>,
    ) -> io::Result<usize> {
        let dev_dir = self
            .control
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/dev"));
        let queried = match query(dev_dir) {
            Ok(gpus) => gpus,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(0);
            }
            Err(err) => return Err(err),
        };

        Ok(self.record_driver_details(queried))
    }

    #[cfg(target_os = "linux")]
    fn record_driver_details(&mut self, queried: Vec<QueriedNvidiaGpu>) -> usize {
        self.driver_details.clear();
        let mismatch = DriverCardDetails {
            mig_mode: None,
            mismatch: true,
        };
        let mut enriched = 0usize;
        for entry in queried {
            let Some(gpu) = self
                .gpus
                .iter_mut()
                .find(|g| g.device.minor == entry.minor_number)
            else {
                continue;
            };
            if !gpu.bus_location.is_empty()
                && !gpu.bus_location.eq_ignore_ascii_case(&entry.bus_location())
            {
                self.driver_details
                    .insert(entry.minor_number, mismatch.clone());
                continue;
            }
            let uuid_mismatch = gpu.uuid.is_some_and(|uuid| {
                entry.uuid_binary.is_some_and(|bytes| bytes != uuid.0)
                    || entry
                        .uuid_ascii
                        .as_deref()
                        .and_then(parse_gpu_uuid)
                        .is_some_and(|ascii| ascii != uuid)
            });
            self.driver_details.insert(
                entry.minor_number,
                DriverCardDetails {
                    mig_mode: entry.mig_mode,
                    mismatch: uuid_mismatch,
                },
            );
            gpu.rm_gpu_id = Some(entry.gpu_id);
            gpu.vram_bytes = entry.vram_bytes;
            enriched += 1;
        }
        enriched
    }

    /// Non-Linux stub for [`Self::populate_driver_details`]; always returns `Ok(0)`.
    #[cfg(not(target_os = "linux"))]
    pub fn populate_driver_details(&mut self) -> io::Result<usize> {
        Ok(0)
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
    gpu.pci_subsystem_vendor_id = read_pci_id(&pci.join("subsystem_vendor"))?;
    gpu.pci_subsystem_device_id = read_pci_id(&pci.join("subsystem_device"))?;
    Ok(gpu)
}

fn parse_strict_u32(text: &str) -> Option<u32> {
    if text.is_empty()
        || !text.bytes().all(|b| b.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return None;
    }
    text.parse().ok()
}

fn parse_mig_slots(minor: u32, caps: &[NvidiaCap]) -> Vec<MigSlot> {
    let prefix = format!("gpu{minor}/mig/");
    let mut gi_caps: BTreeMap<u32, DeviceNode> = BTreeMap::new();
    let mut ci_caps: BTreeMap<(u32, u32), DeviceNode> = BTreeMap::new();

    for cap in caps {
        let Some(rest) = cap.name.strip_prefix(&prefix) else {
            continue;
        };
        let mut parts = rest.split('/');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(gi_seg), Some("access"), None, None) => {
                if let Some(gi_id) = gi_seg.strip_prefix("gi").and_then(parse_strict_u32) {
                    gi_caps.insert(gi_id, cap.device.clone());
                }
            }
            (Some(gi_seg), Some(ci_seg), Some("access"), None) => {
                if let (Some(gi_id), Some(ci_id)) = (
                    gi_seg.strip_prefix("gi").and_then(parse_strict_u32),
                    ci_seg.strip_prefix("ci").and_then(parse_strict_u32),
                ) {
                    ci_caps.insert((gi_id, ci_id), cap.device.clone());
                }
            }
            _ => {}
        }
    }

    let mut slots = Vec::new();
    for ((gi_id, ci_id), ci_cap) in ci_caps {
        let Some(gi_cap) = gi_caps.get(&gi_id) else {
            continue;
        };
        slots.push(MigSlot {
            gi_id,
            ci_id,
            gi_cap: gi_cap.clone(),
            ci_cap,
        });
    }
    slots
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
        pci_subsystem_vendor_id: None,
        pci_subsystem_device_id: None,
        vram_bytes: None,
        rm_gpu_id: None,
        excluded: field(text, "GPU Excluded") == Some("Yes"),
        device: node(root, &format!("dev/nvidia{minor}"), NVIDIA_MAJOR, minor),
        caps: Vec::new(),
        mig_slots: Vec::new(),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A fresh directory under the system's temporary one, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            loop {
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let dir = std::env::temp_dir()
                    .join(format!("rvisor-inventory-unit-{}-{n}", std::process::id()));
                match std::fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("create {}: {e}", dir.display()),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn inventory() -> (NvidiaHost, QueriedNvidiaGpu) {
        let uuid = GpuUuid([7; 16]);
        let query = QueriedNvidiaGpu {
            minor_number: 3,
            gpu_id: 0x300,
            pci_domain: 0,
            pci_bus: 3,
            pci_slot: 0,
            pci_function: 0,
            vram_bytes: None,
            uuid_ascii: Some(uuid.to_string()),
            uuid_binary: Some(uuid.0),
            mig_mode: None,
        };
        let device = DeviceNode {
            path: "dev/nvidia3".into(),
            major: NVIDIA_MAJOR,
            minor: 3,
            present: true,
        };
        let gpu = NvidiaGpu {
            bus_location: query.bus_location(),
            model: "test".into(),
            uuid: Some(uuid),
            pci_vendor_id: None,
            pci_device_id: None,
            pci_subsystem_vendor_id: None,
            pci_subsystem_device_id: None,
            vram_bytes: None,
            rm_gpu_id: None,
            excluded: false,
            device,
            caps: Vec::new(),
            mig_slots: Vec::new(),
        };
        let host = NvidiaHost {
            driver_details: BTreeMap::new(),
            driver_version: "615.71.09".into(),
            gpus: vec![gpu],
            gpu_errors: Vec::new(),
            control: DeviceNode {
                path: "dev/nvidiactl".into(),
                major: NVIDIA_MAJOR,
                minor: NVIDIA_CTL_MINOR,
                present: true,
            },
            uvm: None,
            uvm_tools: None,
            caps: Vec::new(),
        };
        (host, query)
    }

    #[test]
    fn whole_card_slots_follow_driver_mig_mode() {
        let (mut host, mut query) = inventory();
        let whole = GpuSlotKey::whole_gpu(3, GpuUuid([7; 16]));
        assert_eq!(host.assignable_slots(), [whole]);
        for (mode, allowed) in [
            (Some(MigMode::Enabled), false),
            (Some(MigMode::EnablePending), false),
            (Some(MigMode::DisablePending), false),
            (Some(MigMode::Disabled), true),
            (Some(MigMode::Unsupported), true),
            (Some(MigMode::Unknown(99)), true),
            (None, true),
        ] {
            query.mig_mode = mode;
            assert_eq!(host.record_driver_details(vec![query.clone()]), 1);
            let expected = if allowed { vec![whole] } else { vec![] };
            assert_eq!(host.assignable_slots(), expected, "{mode:?}");
        }
    }

    #[test]
    fn driver_uuid_mismatch_skips_whole_card_and_slices() {
        let (mut host, mut query) = inventory();
        query.uuid_binary = Some([8; 16]);
        host.record_driver_details(vec![query.clone()]);
        assert!(host.assignable_slots().is_empty());

        let cap = host.gpus[0].device.clone();
        host.gpus[0].mig_slots.push(MigSlot {
            gi_id: 1,
            ci_id: 2,
            gi_cap: cap.clone(),
            ci_cap: cap,
        });
        query.uuid_binary = None;
        query.uuid_ascii = Some(GpuUuid([8; 16]).to_string());
        query.mig_mode = Some(MigMode::Enabled);
        host.record_driver_details(vec![query.clone()]);
        assert!(host.assignable_slots().is_empty());

        query.uuid_ascii = Some(GpuUuid([7; 16]).to_string());
        host.record_driver_details(vec![query]);
        assert_eq!(
            host.assignable_slots(),
            [GpuSlotKey::mig_slice(3, GpuUuid([7; 16]), 1, 2)]
        );
    }

    #[test]
    fn a_refresh_replaces_the_driver_table_and_a_pci_conflict_vetoes_the_minor() {
        let (mut host, mut query) = inventory();
        let whole = GpuSlotKey::whole_gpu(3, GpuUuid([7; 16]));
        query.mig_mode = Some(MigMode::Enabled);
        assert_eq!(host.record_driver_details(vec![query.clone()]), 1);
        assert!(host.assignable_slots().is_empty());
        assert_eq!(host.record_driver_details(Vec::new()), 0);
        assert_eq!(host.assignable_slots(), [whole]);

        query.mig_mode = Some(MigMode::Disabled);
        query.pci_bus = 4;
        assert_eq!(host.record_driver_details(vec![query]), 0);
        assert!(host.assignable_slots().is_empty());

        let dir = TempDir::new();
        host.control.path = dir.0.join("nvidiactl");
        assert_eq!(host.populate_driver_details().unwrap(), 0);
        assert!(host.assignable_slots().is_empty());
    }
}
