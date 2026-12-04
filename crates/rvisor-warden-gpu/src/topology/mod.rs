//! Host GPU interconnect topology model (NUMA, PCIe switch/root-complex, NVLink P2P,
//! NVLink fabric clique) and deterministic topology-aware GPU slot selection for gang
//! scheduling.
//!
//! This module is pure safe Rust (`#![forbid(unsafe_code)]`) and compiles on every target
//! (including macOS).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sha2::{Digest as _, Sha256};

use crate::inventory::NvidiaHost;

mod select;
#[cfg(test)]
mod tests;

/// `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_*` bit flags from NVIDIA `ctrl0000system.h`.
pub const P2P_CAPS_WRITES_SUPPORTED: u32 = 1 << 0;
pub const P2P_CAPS_READS_SUPPORTED: u32 = 1 << 1;
pub const P2P_CAPS_PROP_SUPPORTED: u32 = 1 << 2;
pub const P2P_CAPS_NVLINK_SUPPORTED: u32 = 1 << 3;
pub const P2P_CAPS_ATOMICS_SUPPORTED: u32 = 1 << 4;
pub const P2P_CAPS_LOOPBACK_SUPPORTED: u32 = 1 << 5;
pub const P2P_CAPS_PCI_SUPPORTED: u32 = 1 << 6;
pub const P2P_CAPS_INDIRECT_WRITES_SUPPORTED: u32 = 1 << 7;
pub const P2P_CAPS_INDIRECT_READS_SUPPORTED: u32 = 1 << 8;
pub const P2P_CAPS_INDIRECT_ATOMICS_SUPPORTED: u32 = 1 << 9;
pub const P2P_CAPS_INDIRECT_NVLINK_SUPPORTED: u32 = 1 << 10;
pub const P2P_CAPS_C2C_SUPPORTED: u32 = 1 << 12;
pub const P2P_CAPS_PCI_BAR1_SUPPORTED: u32 = 1 << 13;

/// Multi-node NVLink fabric probe identity for a GPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct GpuFabricProbe {
    pub cluster_uuid: [u8; 16],
    pub partition_id: u16,
    pub clique_id: u32,
    pub caps: u64,
}

/// Pairwise P2P link capabilities between two host GPUs identified by minor number.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct GpuP2pLink {
    pub minor_a: u32,
    pub minor_b: u32,
    pub caps_mask: u32,
}

impl GpuP2pLink {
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

/// Host-wide GPU interconnect tier, ordered from worst to best.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u8)]
pub enum GpuInterconnectTier {
    #[default]
    None = 0,
    Pcie = 1,
    NvLink = 2,
    NvSwitch = 3,
    NvLinkFabric = 4,
}

/// Pairwise interconnect quality between two GPU slots, ordered from worst to best.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum GpuPairLink {
    Unknown,
    CrossNuma,
    SameNuma,
    PcieHostBridge,
    PcieSwitch { shared_depth: u16 },
    NvLinkIndirect,
    NvLink,
    NvLinkFabric,
    SameCard,
}

/// Per-GPU topology metadata derived from sysfs and NVIDIA RM queries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuTopologyNode {
    pub host_minor: u32,
    pub bus_location: String,
    pub numa_node: Option<u16>,
    pub local_cpulist: Option<String>,
    pub pci_root_complex: Option<String>,
    pub pci_switch_path: Vec<String>,
    pub nvlink_active_links: u16,
    pub nvlink_peers: Vec<u32>,
    pub fabric_probe: Option<GpuFabricProbe>,
}

/// Wire-friendly aggregate GPU topology summary for scheduler/worker gang affinity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostGpuTopologySummary {
    pub interconnect_tier: GpuInterconnectTier,
    pub numa_node_count: u16,
    pub nvlink_island_count: u16,
    pub max_nvlink_island_size: u16,
    pub min_nvlink_links_per_gpu: u16,
    pub fabric_cluster_uuid: Option<[u8; 16]>,
    pub fabric_clique_id: Option<u32>,
}

impl HostGpuTopologySummary {
    /// Deterministic 64-bit domain fingerprint of `(fabric_cluster_uuid, fabric_clique_id)`
    /// using SHA-256 truncated to its first 8 little-endian bytes.
    ///
    /// Returns `None` if this host does not belong to a unified NVLink fabric domain.
    #[must_use]
    pub fn fabric_domain_hash(&self) -> Option<u64> {
        let cluster_uuid = self.fabric_cluster_uuid?;
        let clique_id = self.fabric_clique_id?;
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-nvlink-fabric-v1");
        hasher.update(cluster_uuid);
        hasher.update(clique_id.to_le_bytes());
        let digest: [u8; 32] = hasher.finalize().into();
        Some(u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]))
    }
}

/// Full host GPU topology graph constructed from [`NvidiaHost`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostGpuTopology {
    nodes: Vec<GpuTopologyNode>,
    p2p_caps: BTreeMap<(u32, u32), u32>,
}

fn unordered_pair(a: u32, b: u32) -> (u32, u32) {
    if a <= b { (a, b) } else { (b, a) }
}

impl HostGpuTopology {
    /// Builds a [`HostGpuTopology`] from all non-excluded GPUs in `host`.
    #[must_use]
    pub fn from_nvidia_host(host: &NvidiaHost) -> Self {
        let active_minors: BTreeSet<u32> = host
            .gpus
            .iter()
            .filter(|g| !g.excluded)
            .map(|g| g.device.minor)
            .collect();

        let mut p2p_caps: BTreeMap<(u32, u32), u32> = BTreeMap::new();
        let mut nvlink_peers: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();

        for link in &host.p2p_pairs {
            if link.minor_a == link.minor_b
                || !active_minors.contains(&link.minor_a)
                || !active_minors.contains(&link.minor_b)
            {
                continue;
            }
            let key = unordered_pair(link.minor_a, link.minor_b);
            *p2p_caps.entry(key).or_insert(0) |= link.caps_mask;
            if link.has_any_nvlink() {
                nvlink_peers
                    .entry(link.minor_a)
                    .or_default()
                    .insert(link.minor_b);
                nvlink_peers
                    .entry(link.minor_b)
                    .or_default()
                    .insert(link.minor_a);
            }
        }

        let mut nodes: Vec<GpuTopologyNode> = host
            .gpus
            .iter()
            .filter(|g| !g.excluded)
            .map(|gpu| {
                let minor = gpu.device.minor;
                let peers = nvlink_peers
                    .remove(&minor)
                    .map(|set| set.into_iter().collect())
                    .unwrap_or_default();
                GpuTopologyNode {
                    host_minor: minor,
                    bus_location: gpu.bus_location.clone(),
                    numa_node: gpu.numa_node,
                    local_cpulist: gpu.local_cpulist.clone(),
                    pci_root_complex: gpu.pci_root_complex.clone(),
                    pci_switch_path: gpu.pci_switch_path.clone(),
                    nvlink_active_links: gpu.nvlink_active_links,
                    nvlink_peers: peers,
                    fabric_probe: gpu.fabric_probe,
                }
            })
            .collect();
        nodes.sort_by_key(|n| n.host_minor);

        Self { nodes, p2p_caps }
    }

    /// Returns all non-excluded GPU topology nodes sorted by `host_minor`.
    #[must_use]
    pub fn nodes(&self) -> &[GpuTopologyNode] {
        &self.nodes
    }

    fn node(&self, host_minor: u32) -> Option<&GpuTopologyNode> {
        self.nodes
            .binary_search_by_key(&host_minor, |n| n.host_minor)
            .ok()
            .map(|idx| &self.nodes[idx])
    }

    /// Classifies the interconnect link quality between two GPUs by host minor number.
    #[must_use]
    pub fn pair_link(&self, minor_a: u32, minor_b: u32) -> GpuPairLink {
        if minor_a == minor_b {
            return GpuPairLink::SameCard;
        }
        let (Some(a), Some(b)) = (self.node(minor_a), self.node(minor_b)) else {
            return GpuPairLink::Unknown;
        };

        if let (Some(fa), Some(fb)) = (a.fabric_probe, b.fabric_probe)
            && fa.cluster_uuid == fb.cluster_uuid
            && fa.clique_id == fb.clique_id
        {
            return GpuPairLink::NvLinkFabric;
        }

        if let Some(&mask) = self.p2p_caps.get(&unordered_pair(minor_a, minor_b)) {
            if (mask & P2P_CAPS_NVLINK_SUPPORTED) != 0 {
                return GpuPairLink::NvLink;
            }
            if (mask & P2P_CAPS_INDIRECT_NVLINK_SUPPORTED) != 0 {
                return GpuPairLink::NvLinkIndirect;
            }
        }

        if a.pci_root_complex.is_some() && a.pci_root_complex == b.pci_root_complex {
            let shared_depth = a
                .pci_switch_path
                .iter()
                .zip(&b.pci_switch_path)
                .take_while(|(pa, pb)| pa == pb)
                .count();
            if shared_depth > 0 {
                return GpuPairLink::PcieSwitch {
                    shared_depth: u16::try_from(shared_depth).unwrap_or(u16::MAX),
                };
            }
            return GpuPairLink::PcieHostBridge;
        }

        match (a.numa_node, b.numa_node) {
            (Some(na), Some(nb)) if na == nb => GpuPairLink::SameNuma,
            (Some(_), Some(_)) => GpuPairLink::CrossNuma,
            _ => GpuPairLink::Unknown,
        }
    }

    /// Returns connected components of NVLink-connected GPUs (size >= 2), with each island
    /// sorted ascending by `host_minor` and islands ordered deterministically by first minor.
    #[must_use]
    pub fn nvlink_islands(&self) -> Vec<Vec<u32>> {
        let mut visited = BTreeSet::new();
        let mut islands = Vec::new();

        for node in &self.nodes {
            if node.nvlink_peers.is_empty() || visited.contains(&node.host_minor) {
                continue;
            }
            let mut component = Vec::new();
            let mut queue = VecDeque::new();
            visited.insert(node.host_minor);
            queue.push_back(node.host_minor);

            while let Some(curr) = queue.pop_front() {
                component.push(curr);
                if let Some(curr_node) = self.node(curr) {
                    for &peer in &curr_node.nvlink_peers {
                        if visited.insert(peer) {
                            queue.push_back(peer);
                        }
                    }
                }
            }

            if component.len() >= 2 {
                component.sort_unstable();
                islands.push(component);
            }
        }

        islands.sort_by_key(|island| island[0]);
        islands
    }

    /// Groups GPU minor numbers by NUMA node (`None` when unknown / `-1`).
    #[must_use]
    pub fn numa_groups(&self) -> BTreeMap<Option<u16>, Vec<u32>> {
        let mut groups: BTreeMap<Option<u16>, Vec<u32>> = BTreeMap::new();
        for node in &self.nodes {
            groups
                .entry(node.numa_node)
                .or_default()
                .push(node.host_minor);
        }
        groups
    }

    /// Computes the aggregate [`HostGpuTopologySummary`] for scheduler/worker gang affinity.
    #[must_use]
    pub fn summary(&self) -> HostGpuTopologySummary {
        if self.nodes.is_empty() {
            return HostGpuTopologySummary::default();
        }

        let distinct_numa: BTreeSet<u16> = self.nodes.iter().filter_map(|n| n.numa_node).collect();
        let numa_node_count = u16::try_from(distinct_numa.len()).unwrap_or(u16::MAX);

        let islands = self.nvlink_islands();
        let nvlink_island_count = u16::try_from(islands.len()).unwrap_or(u16::MAX);
        let max_nvlink_island_size = islands
            .iter()
            .map(Vec::len)
            .max()
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(0);

        let min_nvlink_links_per_gpu = self
            .nodes
            .iter()
            .filter(|n| !n.nvlink_peers.is_empty() || n.nvlink_active_links > 0)
            .map(|n| n.nvlink_active_links)
            .min()
            .unwrap_or(0);

        let fabric_cluster_uuid = self.common_fabric_cluster_uuid();
        let fabric_clique_id = self.common_fabric_clique_id();

        let has_nvswitch_mesh = islands.iter().any(|island| {
            island.len() >= 8
                && island.iter().all(|&minor| {
                    self.node(minor)
                        .is_some_and(|n| n.nvlink_peers.len() >= island.len() - 1)
                })
        });

        let has_nvlink =
            !islands.is_empty() || self.nodes.iter().any(|n| n.nvlink_active_links > 0);

        let interconnect_tier = if fabric_cluster_uuid.is_some() && fabric_clique_id.is_some() {
            GpuInterconnectTier::NvLinkFabric
        } else if has_nvswitch_mesh {
            GpuInterconnectTier::NvSwitch
        } else if has_nvlink {
            GpuInterconnectTier::NvLink
        } else {
            GpuInterconnectTier::Pcie
        };

        HostGpuTopologySummary {
            interconnect_tier,
            numa_node_count,
            nvlink_island_count,
            max_nvlink_island_size,
            min_nvlink_links_per_gpu,
            fabric_cluster_uuid,
            fabric_clique_id,
        }
    }

    fn common_fabric_cluster_uuid(&self) -> Option<[u8; 16]> {
        let first = self.nodes.first()?.fabric_probe?.cluster_uuid;
        self.nodes
            .iter()
            .all(|n| n.fabric_probe.is_some_and(|fp| fp.cluster_uuid == first))
            .then_some(first)
    }

    fn common_fabric_clique_id(&self) -> Option<u32> {
        let first = self.nodes.first()?.fabric_probe?.clique_id;
        self.nodes
            .iter()
            .all(|n| n.fabric_probe.is_some_and(|fp| fp.clique_id == first))
            .then_some(first)
    }
}
