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
use rvisor_warden_gpuio::nv_query::{MigMode, QueriedNvidiaGpu, QueriedNvidiaTopology};

use crate::nvidia::GpuUuid;
use crate::scrub::GpuSlotKey;
use crate::topology::{GpuFabricProbe, GpuP2pLink, HostGpuTopology};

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
    /// NUMA node index from `<root>/sys/bus/pci/devices/<bus>/numa_node` (`-1` or absent -> `None`).
    pub numa_node: Option<u16>,
    /// Trimmed non-empty CPU list from `<root>/sys/bus/pci/devices/<bus>/local_cpulist`.
    pub local_cpulist: Option<String>,
    /// PCIe root complex name (e.g. `pci0000:00`) resolved safely under `<root>/sys/devices`.
    pub pci_root_complex: Option<String>,
    /// Upstream PCIe bridge/switch addresses between root complex and this GPU (excluding the GPU itself).
    pub pci_switch_path: Vec<String>,
    /// Active NVLink count; populated by [`NvidiaHost::populate_driver_details`].
    pub nvlink_active_links: u16,
    /// Multi-node NVLink fabric probe identity; populated by [`NvidiaHost::populate_driver_details`].
    pub fabric_probe: Option<GpuFabricProbe>,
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
    /// Pairwise P2P capabilities mapped from RM `gpu_id` to host minor number;
    /// populated by [`NvidiaHost::populate_driver_details`].
    pub p2p_pairs: Vec<GpuP2pLink>,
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
        p2p_pairs: Vec::new(),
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

    /// Builds the host GPU topology view from the current inventory and driver details.
    pub fn topology(&self) -> HostGpuTopology {
        HostGpuTopology::from_nvidia_host(self)
    }

    /// Returns `(mig_mode_enabled_or_changing, driver_mismatch)` for `minor` from the
    /// last driver query (always `(false, false)` on non-Linux or before enrichment).
    pub(crate) fn mig_driver_flags(&self, minor: u32) -> (bool, bool) {
        #[cfg(target_os = "linux")]
        {
            if let Some(details) = self.driver_details.get(&minor) {
                let mig_active = matches!(
                    details.mig_mode,
                    Some(MigMode::Enabled | MigMode::EnablePending | MigMode::DisablePending)
                );
                return (mig_active, details.mismatch);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = minor;
        (false, false)
    }

    /// Enriches discovered GPUs with the RM id, VRAM, UUID check, MIG mode, active NVLink
    /// count, fabric probe identity, and pairwise P2P capabilities by querying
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
        self.populate_driver_topology_with(rvisor_warden_gpuio::nv_query::query_nvidia_topology)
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
        self.populate_driver_topology_with(|dev_dir| {
            query(dev_dir).map(|gpus| QueriedNvidiaTopology {
                gpus,
                p2p_pairs: Vec::new(),
            })
        })
    }

    /// [`Self::populate_driver_details`] with a caller-supplied full topology query
    /// (per-GPU details plus pairwise P2P capability matrix).
    #[cfg(target_os = "linux")]
    pub fn populate_driver_topology_with(
        &mut self,
        query: impl FnOnce(&Path) -> io::Result<QueriedNvidiaTopology>,
    ) -> io::Result<usize> {
        let dev_dir = self
            .control
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/dev"));
        let queried = match query(dev_dir) {
            Ok(topo) => topo,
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

        Ok(self.record_driver_topology(queried))
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(not(test), allow(dead_code))]
    fn record_driver_details(&mut self, queried: Vec<QueriedNvidiaGpu>) -> usize {
        self.record_driver_topology(QueriedNvidiaTopology {
            gpus: queried,
            p2p_pairs: Vec::new(),
        })
    }

    #[cfg(target_os = "linux")]
    fn record_driver_topology(&mut self, queried: QueriedNvidiaTopology) -> usize {
        self.driver_details.clear();
        self.p2p_pairs.clear();
        let mismatch = DriverCardDetails {
            mig_mode: None,
            mismatch: true,
        };
        let mut gpu_id_to_minor = BTreeMap::new();
        let mut enriched = 0usize;
        for entry in queried.gpus {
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
            gpu.nvlink_active_links = entry.nvlink_active_links;
            gpu.fabric_probe = entry.fabric_probe.map(|fp| GpuFabricProbe {
                cluster_uuid: fp.cluster_uuid,
                partition_id: fp.fabric_partition_id,
                clique_id: fp.fabric_clique_id,
                caps: fp.fabric_caps,
            });
            if !uuid_mismatch {
                gpu_id_to_minor.insert(entry.gpu_id, entry.minor_number);
            }
            enriched += 1;
        }
        for pair in queried.p2p_pairs {
            if let (Some(&minor_a), Some(&minor_b)) = (
                gpu_id_to_minor.get(&pair.gpu_id_a),
                gpu_id_to_minor.get(&pair.gpu_id_b),
            ) && minor_a != minor_b
            {
                self.p2p_pairs.push(GpuP2pLink {
                    minor_a,
                    minor_b,
                    caps_mask: pair.caps_mask,
                });
            }
        }
        enriched
    }

    /// Non-Linux stub for [`Self::populate_driver_details`]; always returns `Ok(0)`.
    #[cfg(not(target_os = "linux"))]
    pub fn populate_driver_details(&mut self) -> io::Result<usize> {
        Ok(0)
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(gpus: Vec<NvidiaGpu>, p2p_pairs: Vec<GpuP2pLink>) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            driver_details: BTreeMap::new(),
            driver_version: "580.95.05".into(),
            gpus,
            gpu_errors: Vec::new(),
            control: DeviceNode {
                path: PathBuf::from("/dev/nvidiactl"),
                major: NVIDIA_MAJOR,
                minor: NVIDIA_CTL_MINOR,
                present: true,
            },
            uvm: None,
            uvm_tools: None,
            caps: Vec::new(),
            p2p_pairs,
        }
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
    if let Some((canon_pci, is_symlink, rel)) = resolve_contained_pci_dir(root, &pci) {
        gpu.pci_vendor_id = read_pci_id(&canon_pci.join("vendor"))?;
        gpu.pci_device_id = read_pci_id(&canon_pci.join("device"))?;
        gpu.pci_subsystem_vendor_id = read_pci_id(&canon_pci.join("subsystem_vendor"))?;
        gpu.pci_subsystem_device_id = read_pci_id(&canon_pci.join("subsystem_device"))?;
        gpu.numa_node = read_numa_node(&canon_pci.join("numa_node"))?;
        gpu.local_cpulist = read_trimmed_nonempty(&canon_pci.join("local_cpulist"))?;
        if is_symlink {
            let (pci_root_complex, pci_switch_path) = parse_pci_topology_rel(&rel);
            gpu.pci_root_complex = pci_root_complex;
            gpu.pci_switch_path = pci_switch_path;
        }
    }
    Ok(gpu)
}

fn read_numa_node(path: &Path) -> io::Result<Option<u16>> {
    let Some(text) = read_optional(path)? else {
        return Ok(None);
    };
    let Ok(raw) = text.trim().parse::<i32>() else {
        return Ok(None);
    };
    Ok(u16::try_from(raw).ok())
}

fn read_trimmed_nonempty(path: &Path) -> io::Result<Option<String>> {
    Ok(read_optional(path)?.and_then(|text| {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }))
}

fn is_pci_root_complex_segment(seg: &str) -> bool {
    seg.strip_prefix("pci")
        .is_some_and(|rest| rest.contains(':'))
}

/// Resolves `<root>/sys/bus/pci/devices/<bus>` and enforces that its canonical target stays
/// strictly inside canonical `root` so escaping symlinks cannot read host sysfs outside `root`.
fn resolve_contained_pci_dir(
    root: &Path,
    pci_device_path: &Path,
) -> Option<(PathBuf, bool, PathBuf)> {
    let meta = fs::symlink_metadata(pci_device_path).ok()?;
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_pci = fs::canonicalize(pci_device_path).ok()?;
    let rel = canon_pci.strip_prefix(&canon_root).ok()?.to_path_buf();
    Some((canon_pci, meta.file_type().is_symlink(), rel))
}

/// Extracts `(pci_root_complex, pci_switch_path)` (excluding the leaf GPU bus address itself)
/// from a root-relative path under `sys/devices`.
fn parse_pci_topology_rel(rel: &Path) -> (Option<String>, Vec<String>) {
    let Ok(under_devices) = rel.strip_prefix("sys/devices") else {
        return (None, Vec::new());
    };
    let segments: Vec<&str> = under_devices
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    let Some(rc_idx) = segments.iter().position(|s| is_pci_root_complex_segment(s)) else {
        return (None, Vec::new());
    };
    let root_complex = segments[rc_idx].to_owned();
    let tail = &segments[rc_idx + 1..];
    let switch_path = if tail.len() > 1 {
        tail[..tail.len() - 1]
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    (Some(root_complex), switch_path)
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
    let rest = text.strip_prefix("GPU-")?.as_bytes();
    if rest.len() != 36
        || rest[8] != b'-'
        || rest[13] != b'-'
        || rest[18] != b'-'
        || rest[23] != b'-'
    {
        return None;
    }
    let mut hex = [0u8; 32];
    hex[0..8].copy_from_slice(&rest[0..8]);
    hex[8..12].copy_from_slice(&rest[9..13]);
    hex[12..16].copy_from_slice(&rest[14..18]);
    hex[16..20].copy_from_slice(&rest[19..23]);
    hex[20..32].copy_from_slice(&rest[24..36]);
    let hex_str = std::str::from_utf8(&hex).ok()?;
    rvisor_common::hex::decode_array::<16>(hex_str)
        .ok()
        .map(GpuUuid)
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
        numa_node: None,
        local_cpulist: None,
        pci_root_complex: None,
        pci_switch_path: Vec::new(),
        nvlink_active_links: 0,
        fabric_probe: None,
        excluded: field(text, "GPU Excluded") == Some("Yes"),
        device: node(root, &format!("dev/nvidia{minor}"), NVIDIA_MAJOR, minor),
        caps: Vec::new(),
        mig_slots: Vec::new(),
    })
}

#[cfg(test)]
#[path = "inventory_test.rs"]
mod tests;
