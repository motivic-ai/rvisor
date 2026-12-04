use std::fs;
use std::path::{Path, PathBuf};

use crate::inventory::{DeviceNode, NVIDIA_MAJOR, NvidiaGpu, NvidiaHost, host_gpu_inventory};
use crate::nvidia::GpuUuid;
use crate::scrub::GpuSlotKey;

use super::*;

fn uuid_for(minor: u32) -> GpuUuid {
    let mut bytes = [0u8; 16];
    bytes[0] = 0xAA;
    bytes[12..16].copy_from_slice(&minor.to_be_bytes());
    GpuUuid(bytes)
}

fn slot_for(minor: u32) -> GpuSlotKey {
    GpuSlotKey::whole_gpu(minor, uuid_for(minor))
}

fn make_gpu(
    minor: u32,
    numa_node: Option<u16>,
    pci_root_complex: Option<&str>,
    pci_switch_path: &[&str],
    nvlink_active_links: u16,
    fabric_probe: Option<GpuFabricProbe>,
) -> NvidiaGpu {
    NvidiaGpu {
        bus_location: format!("0000:{:02x}:00.0", minor + 1),
        model: "Test GPU".into(),
        uuid: Some(uuid_for(minor)),
        pci_vendor_id: Some(0x10de),
        pci_device_id: Some(0x2330),
        pci_subsystem_vendor_id: None,
        pci_subsystem_device_id: None,
        vram_bytes: Some(80 << 30),
        rm_gpu_id: Some(0x1000 + minor),
        numa_node,
        local_cpulist: numa_node.map(|n| format!("{}-{}", n * 32, n * 32 + 31)),
        pci_root_complex: pci_root_complex.map(str::to_owned),
        pci_switch_path: pci_switch_path.iter().map(|s| (*s).to_owned()).collect(),
        nvlink_active_links,
        fabric_probe,
        excluded: false,
        device: DeviceNode {
            path: PathBuf::from(format!("/dev/nvidia{minor}")),
            major: NVIDIA_MAJOR,
            minor,
            present: true,
        },
        caps: Vec::new(),
        mig_slots: Vec::new(),
    }
}

fn nvlink_clique_pairs(minors: &[u32]) -> Vec<GpuP2pLink> {
    let mut pairs = Vec::new();
    for &a in minors {
        for &b in minors {
            if a != b {
                pairs.push(GpuP2pLink {
                    minor_a: a,
                    minor_b: b,
                    caps_mask: P2P_CAPS_NVLINK_SUPPORTED
                        | P2P_CAPS_READS_SUPPORTED
                        | P2P_CAPS_WRITES_SUPPORTED,
                });
            }
        }
    }
    pairs
}

#[test]
fn single_pcie_gpu_with_unknown_numa() {
    let gpu = make_gpu(0, None, Some("pci0000:00"), &["0000:00:01.0"], 0, None);
    let host = NvidiaHost::from_parts_for_test(vec![gpu], Vec::new());
    let topo = host.topology();

    assert_eq!(topo.nodes().len(), 1);
    assert!(topo.nvlink_islands().is_empty());
    assert_eq!(topo.pair_link(0, 0), GpuPairLink::SameCard);

    let summary = topo.summary();
    assert_eq!(summary.interconnect_tier, GpuInterconnectTier::Pcie);
    assert_eq!(summary.numa_node_count, 0);
    assert_eq!(summary.nvlink_island_count, 0);
    assert_eq!(summary.max_nvlink_island_size, 0);
    assert_eq!(summary.min_nvlink_links_per_gpu, 0);
    assert_eq!(summary.fabric_cluster_uuid, None);
    assert_eq!(summary.fabric_clique_id, None);
    assert_eq!(summary.fabric_domain_hash(), None);

    let avail = vec![slot_for(0)];
    assert_eq!(topo.select_best_slots(&avail, 0), Vec::new());
    assert_eq!(topo.select_best_slots(&avail, 1), vec![slot_for(0)]);
    assert_eq!(topo.select_best_slots(&avail, 2), Vec::new());
}

#[test]
fn eight_gpu_nvswitch_dgx_topology() {
    let gpus: Vec<NvidiaGpu> = (0..8)
        .map(|m| {
            let numa = if m < 4 { Some(0) } else { Some(1) };
            let rc = if m < 4 { "pci0000:00" } else { "pci0000:80" };
            make_gpu(m, numa, Some(rc), &["0000:00:01.0"], 18, None)
        })
        .collect();
    let pairs = nvlink_clique_pairs(&[0, 1, 2, 3, 4, 5, 6, 7]);
    let host = NvidiaHost::from_parts_for_test(gpus, pairs);
    let topo = host.topology();

    assert_eq!(topo.nvlink_islands(), vec![vec![0, 1, 2, 3, 4, 5, 6, 7]]);
    assert_eq!(topo.pair_link(0, 7), GpuPairLink::NvLink);

    let summary = topo.summary();
    assert_eq!(summary.interconnect_tier, GpuInterconnectTier::NvSwitch);
    assert_eq!(summary.numa_node_count, 2);
    assert_eq!(summary.nvlink_island_count, 1);
    assert_eq!(summary.max_nvlink_island_size, 8);
    assert_eq!(summary.min_nvlink_links_per_gpu, 18);

    // Selecting 4 GPUs prefers a single NUMA node (0..4) over spanning both NUMA nodes.
    let all_slots: Vec<GpuSlotKey> = (0..8).map(slot_for).collect();
    let picked = topo.select_best_slots(&all_slots, 4);
    assert_eq!(
        picked,
        vec![slot_for(0), slot_for(1), slot_for(2), slot_for(3)]
    );
}

#[test]
fn dual_four_gpu_nvlink_islands_best_fit_avoids_fragmentation() {
    let gpus: Vec<NvidiaGpu> = (0..8)
        .map(|m| {
            let numa = if m < 4 { Some(0) } else { Some(1) };
            let rc = if m < 4 { "pci0000:00" } else { "pci0000:80" };
            make_gpu(m, numa, Some(rc), &[], 12, None)
        })
        .collect();
    let mut pairs = nvlink_clique_pairs(&[0, 1, 2, 3]);
    pairs.extend(nvlink_clique_pairs(&[4, 5, 6, 7]));
    let host = NvidiaHost::from_parts_for_test(gpus, pairs);
    let topo = host.topology();

    assert_eq!(
        topo.nvlink_islands(),
        vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7]]
    );
    assert_eq!(topo.pair_link(0, 3), GpuPairLink::NvLink);
    assert_eq!(topo.pair_link(0, 4), GpuPairLink::CrossNuma);

    let summary = topo.summary();
    assert_eq!(summary.interconnect_tier, GpuInterconnectTier::NvLink);
    assert_eq!(summary.nvlink_island_count, 2);
    assert_eq!(summary.max_nvlink_island_size, 4);
    assert_eq!(summary.min_nvlink_links_per_gpu, 12);

    // Requesting 4 GPUs picks an intact 4-GPU island even when input order is shuffled.
    let shuffled = vec![
        slot_for(5),
        slot_for(1),
        slot_for(6),
        slot_for(2),
        slot_for(7),
        slot_for(0),
        slot_for(4),
        slot_for(3),
    ];
    let picked4 = topo.select_best_slots(&shuffled, 4);
    assert_eq!(
        picked4,
        vec![slot_for(0), slot_for(1), slot_for(2), slot_for(3)]
    );

    // Island 0 has 4 free GPUs [0,1,2,3], Island 1 has 2 free GPUs [4,5].
    // Requesting 2 GPUs must pick [4,5] to keep Island 0 intact!
    let avail_high_small = vec![
        slot_for(0),
        slot_for(1),
        slot_for(2),
        slot_for(3),
        slot_for(4),
        slot_for(5),
    ];
    assert_eq!(
        topo.select_best_slots(&avail_high_small, 2),
        vec![slot_for(4), slot_for(5)]
    );
    // Requesting 1 GPU also prefers the smaller 2-free island [4,5] -> picks 4.
    assert_eq!(
        topo.select_best_slots(&avail_high_small, 1),
        vec![slot_for(4)]
    );

    // Symmetric check: Island 0 has 2 free [0,1], Island 1 has 4 free [4,5,6,7].
    let avail_low_small = vec![
        slot_for(0),
        slot_for(1),
        slot_for(4),
        slot_for(5),
        slot_for(6),
        slot_for(7),
    ];
    assert_eq!(
        topo.select_best_slots(&avail_low_small, 2),
        vec![slot_for(0), slot_for(1)]
    );
}

#[test]
fn multi_node_nvlink_fabric_probe_summary_and_domain_hash() {
    let cluster = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x01,
    ];
    let probe = GpuFabricProbe {
        cluster_uuid: cluster,
        partition_id: 1,
        clique_id: 7,
        caps: 0x3,
    };
    let gpus: Vec<NvidiaGpu> = (0..4)
        .map(|m| make_gpu(m, Some(0), Some("pci0000:00"), &[], 18, Some(probe)))
        .collect();
    let pairs = nvlink_clique_pairs(&[0, 1, 2, 3]);
    let host = NvidiaHost::from_parts_for_test(gpus, pairs);
    let topo = host.topology();

    assert_eq!(topo.pair_link(0, 3), GpuPairLink::NvLinkFabric);
    let summary = topo.summary();
    assert_eq!(summary.interconnect_tier, GpuInterconnectTier::NvLinkFabric);
    assert_eq!(summary.fabric_cluster_uuid, Some(cluster));
    assert_eq!(summary.fabric_clique_id, Some(7));

    let hash_a = summary.fabric_domain_hash().expect("fabric domain hash");
    let hash_b = summary.fabric_domain_hash().expect("deterministic hash");
    assert_eq!(hash_a, hash_b);

    // Different clique ID produces a different domain hash.
    let mut other_summary = summary;
    other_summary.fabric_clique_id = Some(8);
    assert_ne!(hash_a, other_summary.fabric_domain_hash().unwrap());
}

#[test]
fn pcie_only_dual_socket_switch_hierarchy_and_selection() {
    // Socket 0 (NUMA 0):
    //   GPU 0 and GPU 1 share PCIe switch 0000:00:01.0 -> 0000:01:00.0 (depth 2, PIX)
    //   GPU 2 is on the same root complex pci0000:00 without sharing the switch (PHB)
    //   GPU 3 is on a different root complex pci0000:40 on NUMA 0 (NODE)
    // Socket 1 (NUMA 1):
    //   GPU 4 is on pci0000:80 on NUMA 1 (SYS)
    let gpus = vec![
        make_gpu(
            0,
            Some(0),
            Some("pci0000:00"),
            &["0000:00:01.0", "0000:01:00.0"],
            0,
            None,
        ),
        make_gpu(
            1,
            Some(0),
            Some("pci0000:00"),
            &["0000:00:01.0", "0000:01:00.0"],
            0,
            None,
        ),
        make_gpu(2, Some(0), Some("pci0000:00"), &["0000:00:02.0"], 0, None),
        make_gpu(3, Some(0), Some("pci0000:40"), &["0000:40:01.0"], 0, None),
        make_gpu(4, Some(1), Some("pci0000:80"), &["0000:80:01.0"], 0, None),
    ];
    let host = NvidiaHost::from_parts_for_test(gpus, Vec::new());
    let topo = host.topology();

    assert_eq!(
        topo.pair_link(0, 1),
        GpuPairLink::PcieSwitch { shared_depth: 2 }
    );
    assert_eq!(topo.pair_link(0, 2), GpuPairLink::PcieHostBridge);
    assert_eq!(topo.pair_link(0, 3), GpuPairLink::SameNuma);
    assert_eq!(topo.pair_link(0, 4), GpuPairLink::CrossNuma);

    assert!(topo.pair_link(0, 1) > topo.pair_link(0, 2));
    assert!(topo.pair_link(0, 2) > topo.pair_link(0, 3));
    assert!(topo.pair_link(0, 3) > topo.pair_link(0, 4));
    assert!(GpuPairLink::NvLink > GpuPairLink::NvLinkIndirect);
    assert!(GpuPairLink::NvLinkIndirect > GpuPairLink::PcieSwitch { shared_depth: 2 });

    // Selecting 2 GPUs from [4, 3, 2, 1, 0] must pick the same-switch pair [0, 1].
    let avail = vec![
        slot_for(4),
        slot_for(3),
        slot_for(2),
        slot_for(1),
        slot_for(0),
    ];
    assert_eq!(
        topo.select_best_slots(&avail, 2),
        vec![slot_for(0), slot_for(1)]
    );
}

#[test]
fn mig_slices_same_card_rank_and_large_candidate_fallback() {
    let gpus = vec![
        make_gpu(0, Some(0), Some("pci0000:00"), &["0000:00:01.0"], 0, None),
        make_gpu(1, Some(0), Some("pci0000:00"), &["0000:00:01.0"], 0, None),
        make_gpu(2, Some(1), Some("pci0000:80"), &["0000:80:01.0"], 0, None),
    ];
    let host = NvidiaHost::from_parts_for_test(gpus, Vec::new());
    let topo = host.topology();

    let s0_a = GpuSlotKey::mig_slice(0, uuid_for(0), 1, 0);
    let s0_b = GpuSlotKey::mig_slice(0, uuid_for(0), 2, 0);
    let s1 = slot_for(1);
    let s2 = slot_for(2);

    // Same-card MIG slices rank above PCIe switch peers.
    assert_eq!(
        topo.select_best_slots(&[s2, s1, s0_b, s0_a], 2),
        vec![s0_a, s0_b]
    );

    // Exercise the n > 16 greedy/island-first path with 21 MIG slices across 3 GPUs.
    // NUMA 0 holds 14 free slices (minors 0+1) while NUMA 1 holds 7 (minor 2):
    // best-fit preserves the larger 14-slice NUMA 0 group by placing all 4 slices on minor 2.
    let mut many = Vec::new();
    for minor in 0..3 {
        for gi in 0..7 {
            many.push(GpuSlotKey::mig_slice(minor, uuid_for(minor), gi, 0));
        }
    }
    let picked = topo.select_best_slots(&many, 4);
    assert_eq!(picked.len(), 4);
    assert!(picked.iter().all(|s| s.host_minor == 2));

    // When both cards on NUMA 0 are equal candidates (14 slices on NUMA 0 vs 0 on NUMA 1),
    // deterministic tie-breaking picks minor 0.
    let numa0_only: Vec<_> = many.iter().copied().filter(|s| s.host_minor < 2).collect();
    let picked_tie = topo.select_best_slots(&numa0_only, 4);
    assert_eq!(picked_tie.len(), 4);
    assert!(picked_tie.iter().all(|s| s.host_minor == 0));
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn sysfs_numa_cpulist_pcie_symlink_and_root_containment() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    write_file(
        &root.join("proc/devices"),
        "Character devices:\n195 nvidia-frontend\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.95.05  Tue Jan 1 00:00:00 UTC 2026\n",
    );

    let gpu_info = |bus: &str, minor: u32, uuid: &str| {
        format!(
            "Model: \t\t NVIDIA H100\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t {uuid}\n\
             Bus Location: \t {bus}\n\
             Device Minor: \t {minor}\n\
             GPU Excluded: \t No\n"
        )
    };

    // GPU 0: real relative symlink inside <root>/sys/devices/pci0000:00/...
    let bus0 = "0000:02:00.0";
    write_file(
        &root.join(format!("proc/driver/nvidia/gpus/{bus0}/information")),
        &gpu_info(bus0, 0, "GPU-11111111-1111-1111-1111-111111111111"),
    );
    let real_pci0 = root.join("sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0/0000:02:00.0");
    write_file(&real_pci0.join("vendor"), "0x10de\n");
    write_file(&real_pci0.join("device"), "0x2330\n");
    write_file(&real_pci0.join("numa_node"), "1\n");
    write_file(&real_pci0.join("local_cpulist"), "32-63\n");
    fs::create_dir_all(root.join("sys/bus/pci/devices")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        "../../../devices/pci0000:00/0000:00:01.0/0000:01:00.0/0000:02:00.0",
        root.join(format!("sys/bus/pci/devices/{bus0}")),
    )
    .unwrap();

    // GPU 1: plain directory (no symlink) and numa_node = -1 -> None.
    let bus1 = "0000:03:00.0";
    write_file(
        &root.join(format!("proc/driver/nvidia/gpus/{bus1}/information")),
        &gpu_info(bus1, 1, "GPU-22222222-2222-2222-2222-222222222222"),
    );
    let plain_pci1 = root.join(format!("sys/bus/pci/devices/{bus1}"));
    write_file(&plain_pci1.join("vendor"), "0x10de\n");
    write_file(&plain_pci1.join("numa_node"), "-1\n");
    write_file(&plain_pci1.join("local_cpulist"), "   \n");

    // GPU 2: symlink escaping <root> into an outside tempdir must be ignored safely
    // (neither PCI IDs, NUMA, cpulist, nor PCIe path may leak from outside <root>).
    let outside = tempfile::tempdir().unwrap();
    let escaped_target = outside
        .path()
        .join("sys/devices/pci0000:ff/0000:ff:01.0/0000:04:00.0");
    write_file(&escaped_target.join("vendor"), "0x10de\n");
    write_file(&escaped_target.join("numa_node"), "3\n");
    write_file(&escaped_target.join("local_cpulist"), "0-7\n");
    let bus2 = "0000:04:00.0";
    write_file(
        &root.join(format!("proc/driver/nvidia/gpus/{bus2}/information")),
        &gpu_info(bus2, 2, "GPU-33333333-3333-3333-3333-333333333333"),
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &escaped_target,
        root.join(format!("sys/bus/pci/devices/{bus2}")),
    )
    .unwrap();

    let host = host_gpu_inventory(root).unwrap().nvidia.unwrap();
    assert_eq!(host.gpus.len(), 3);

    let g0 = &host.gpus[0];
    assert_eq!(g0.numa_node, Some(1));
    assert_eq!(g0.local_cpulist.as_deref(), Some("32-63"));
    #[cfg(unix)]
    {
        assert_eq!(g0.pci_root_complex.as_deref(), Some("pci0000:00"));
        assert_eq!(
            g0.pci_switch_path,
            vec!["0000:00:01.0".to_owned(), "0000:01:00.0".to_owned()]
        );
    }

    let g1 = &host.gpus[1];
    assert_eq!(g1.numa_node, None);
    assert_eq!(g1.local_cpulist, None);
    assert_eq!(g1.pci_root_complex, None);
    assert!(g1.pci_switch_path.is_empty());

    let g2 = &host.gpus[2];
    assert_eq!(g2.pci_vendor_id, None);
    assert_eq!(g2.numa_node, None);
    assert_eq!(g2.local_cpulist, None);
    assert_eq!(g2.pci_root_complex, None);
    assert!(g2.pci_switch_path.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn p2p_caps_constants_match_gpuio_wire_bits() {
    use rvisor_warden_gpuio::nv_query as io_q;

    assert_eq!(P2P_CAPS_WRITES_SUPPORTED, io_q::P2P_CAPS_WRITES_SUPPORTED);
    assert_eq!(P2P_CAPS_READS_SUPPORTED, io_q::P2P_CAPS_READS_SUPPORTED);
    assert_eq!(P2P_CAPS_NVLINK_SUPPORTED, io_q::P2P_CAPS_NVLINK_SUPPORTED);
    assert_eq!(P2P_CAPS_PCI_SUPPORTED, io_q::P2P_CAPS_PCI_SUPPORTED);
    assert_eq!(
        P2P_CAPS_INDIRECT_NVLINK_SUPPORTED,
        io_q::P2P_CAPS_INDIRECT_NVLINK_SUPPORTED
    );
    assert_eq!(P2P_CAPS_C2C_SUPPORTED, io_q::P2P_CAPS_C2C_SUPPORTED);
}

#[cfg(target_os = "linux")]
#[test]
fn populate_driver_topology_with_maps_rm_gpu_ids_to_minors() {
    use rvisor_warden_gpuio::nv_query::{
        GpuFabricProbeInfo, P2pPairCaps, QueriedNvidiaGpu, QueriedNvidiaTopology,
    };

    let mut host = NvidiaHost::from_parts_for_test(
        vec![
            make_gpu(0, Some(0), Some("pci0000:00"), &[], 0, None),
            make_gpu(2, Some(0), Some("pci0000:00"), &[], 0, None),
        ],
        Vec::new(),
    );
    let cluster = [0x5A; 16];
    let topo_reply = QueriedNvidiaTopology {
        gpus: vec![
            QueriedNvidiaGpu {
                minor_number: 0,
                gpu_id: 0xAA00,
                pci_domain: 0,
                pci_bus: 1,
                pci_slot: 0,
                pci_function: 0,
                vram_bytes: Some(80 << 30),
                uuid_ascii: None,
                uuid_binary: Some(uuid_for(0).0),
                mig_mode: None,
                nvlink_active_links: 18,
                fabric_probe: Some(GpuFabricProbeInfo {
                    cluster_uuid: cluster,
                    fabric_partition_id: 1,
                    fabric_clique_id: 9,
                    fabric_caps: 0x1,
                }),
            },
            QueriedNvidiaGpu {
                minor_number: 2,
                gpu_id: 0xBB00,
                pci_domain: 0,
                pci_bus: 3,
                pci_slot: 0,
                pci_function: 0,
                vram_bytes: Some(80 << 30),
                uuid_ascii: None,
                uuid_binary: Some(uuid_for(2).0),
                mig_mode: None,
                nvlink_active_links: 18,
                fabric_probe: Some(GpuFabricProbeInfo {
                    cluster_uuid: cluster,
                    fabric_partition_id: 1,
                    fabric_clique_id: 9,
                    fabric_caps: 0x1,
                }),
            },
        ],
        p2p_pairs: vec![P2pPairCaps {
            gpu_id_a: 0xAA00,
            gpu_id_b: 0xBB00,
            caps_mask: P2P_CAPS_NVLINK_SUPPORTED,
        }],
    };

    let matched = host
        .populate_driver_topology_with(|_| Ok(topo_reply))
        .unwrap();
    assert_eq!(matched, 2);
    assert_eq!(host.gpus[0].nvlink_active_links, 18);
    assert_eq!(host.gpus[1].nvlink_active_links, 18);
    assert_eq!(host.p2p_pairs.len(), 1);
    assert_eq!(host.p2p_pairs[0].minor_a, 0);
    assert_eq!(host.p2p_pairs[0].minor_b, 2);
    assert!(host.p2p_pairs[0].has_nvlink());

    let topo = host.topology();
    assert_eq!(topo.nvlink_islands(), vec![vec![0, 2]]);
    assert_eq!(topo.pair_link(0, 2), GpuPairLink::NvLinkFabric);
    assert_eq!(
        topo.summary().interconnect_tier,
        GpuInterconnectTier::NvLinkFabric
    );
}
