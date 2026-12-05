use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::inventory::{DeviceNode, GpuSlotDetail, MigSlot, NVIDIA_MAJOR, NvidiaGpu, NvidiaHost};
use crate::nvidia::GpuUuid;
use crate::scrub::GpuSlotKey;

use super::*;

fn dev_node(minor: u32) -> DeviceNode {
    DeviceNode {
        path: PathBuf::from(format!("/dev/nvidia{minor}")),
        major: NVIDIA_MAJOR,
        minor,
        present: true,
    }
}

fn cap_node(cap_minor: u32) -> DeviceNode {
    DeviceNode {
        path: PathBuf::from(format!("/dev/nvidia-caps/nvidia-cap{cap_minor}")),
        major: 234,
        minor: cap_minor,
        present: true,
    }
}

fn sample_gpu(
    minor: u32,
    model: &str,
    pci_device_id: Option<u16>,
    mig_slots: Vec<MigSlot>,
) -> NvidiaGpu {
    NvidiaGpu {
        bus_location: format!("0000:{minor:02x}:00.0"),
        model: model.into(),
        uuid: Some(GpuUuid([0xA0 + minor as u8; 16])),
        pci_vendor_id: Some(NVIDIA_PCI_VENDOR_ID),
        pci_device_id,
        pci_subsystem_vendor_id: None,
        pci_subsystem_device_id: None,
        vram_bytes: Some(80 * 1024 * 1024 * 1024),
        rm_gpu_id: Some(minor + 1),
        numa_node: Some(0),
        local_cpulist: Some("0-31".into()),
        pci_root_complex: None,
        pci_switch_path: Vec::new(),
        nvlink_active_links: 0,
        fabric_probe: None,
        excluded: false,
        device: dev_node(minor),
        caps: Vec::new(),
        mig_slots,
    }
}

#[test]
fn parse_mig_profile_handles_standard_and_invalid_profiles() {
    assert_eq!(
        parse_mig_profile("1g.10gb"),
        Some(MigProfileSpec {
            units: 1,
            memory_gib: 10,
            media_engine: false,
            raw: "1g.10gb".into(),
        })
    );
    assert_eq!(
        parse_mig_profile("1G.10GB+ME"),
        Some(MigProfileSpec {
            units: 1,
            memory_gib: 10,
            media_engine: true,
            raw: "1g.10gb+me".into(),
        })
    );
    assert_eq!(
        parse_mig_profile("3g.71gb"),
        Some(MigProfileSpec {
            units: 3,
            memory_gib: 71,
            media_engine: false,
            raw: "3g.71gb".into(),
        })
    );
    assert_eq!(
        parse_mig_profile("7g.141gb"),
        Some(MigProfileSpec {
            units: 7,
            memory_gib: 141,
            media_engine: false,
            raw: "7g.141gb".into(),
        })
    );

    for invalid in [
        "", "0g.10gb", "1g.0gb", "01g.10gb", "1g.10mb", "whole", "2g",
    ] {
        assert_eq!(
            parse_mig_profile(invalid),
            None,
            "expected None for {invalid:?}"
        );
    }
}

#[test]
fn infer_max_mig_units_covers_datacenter_and_non_mig_gpus() {
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x2330), "NVIDIA H100 80GB HBM3"),
        Some(7)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x20B2), "NVIDIA A100-SXM4-80GB"),
        Some(7)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x2335), "NVIDIA H200"),
        Some(7)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x2901), "NVIDIA B200"),
        Some(7)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x20B7), "NVIDIA A30"),
        Some(4)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), None, "NVIDIA RTX PRO 6000 Blackwell Server"),
        Some(4)
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x2B85), "NVIDIA GeForce RTX 5090"),
        None
    );
    assert_eq!(
        infer_max_mig_units(Some(0x10de), Some(0x26B9), "NVIDIA L40S"),
        None
    );
    assert_eq!(
        infer_max_mig_units(Some(0x1002), Some(0x2330), "H100"),
        None
    );
}

#[test]
fn single_sandbox_proportional_cap_never_oversubscribes_or_strands() {
    let host = HostResources {
        cpu_millicores: 192_000,
        memory_bytes: 2 * 1024 * 1024 * 1024 * 1024, // 2 TiB
        nvme_bytes: 30_000_000_000_000,              // 30 TB
        net_egress_bps: 400_000_000_000,             // 400 Gbps
    };
    let host_gpus = 8u16;
    let max_units = 7u16;
    let per_card_cpu = host.cpu_millicores / u64::from(host_gpus);
    let per_card_mem = host.memory_bytes / u64::from(host_gpus);

    // Exhaustively check valid unit partitions of 7: [1;7], [2,2,3], [4,3], [7].
    for partition in [
        vec![1u16, 1, 1, 1, 1, 1, 1],
        vec![2, 2, 3],
        vec![4, 3],
        vec![1, 2, 4],
        vec![7],
    ] {
        let mut sum = HostResources::default();
        for &k in &partition {
            let share =
                ProportionalHostShare::for_single_sandbox(host, host_gpus, max_units, k).unwrap();
            assert!(share.validate(share.cap).is_ok());
            assert!(matches!(
                share.validate(HostResources {
                    cpu_millicores: share.cap.cpu_millicores + 1,
                    ..share.cap
                }),
                Err(MigBudgetError::CpuCapExceeded { .. })
            ));
            sum = sum.checked_add(share.cap).unwrap();
        }
        assert!(sum.cpu_millicores <= per_card_cpu);
        assert!(sum.memory_bytes <= per_card_mem);
    }

    assert!(matches!(
        ProportionalHostShare::for_single_sandbox(host, 8, 7, 0),
        Err(MigBudgetError::InvalidMigUnits { .. })
    ));
    assert!(matches!(
        ProportionalHostShare::for_single_sandbox(host, 8, 7, 8),
        Err(MigBudgetError::InvalidMigUnits { .. })
    ));
}

#[test]
fn pooled_same_host_job_group_budget_allows_skewed_distribution_within_k_over_max() {
    let host = HostResources {
        cpu_millicores: 112_000, // 14,000 mCPU per card on 8-GPU host -> 2,000 mCPU per 1/7 unit
        memory_bytes: 560 * 1024 * 1024 * 1024, // 70 GiB/card -> 10 GiB per 1/7 unit
        nvme_bytes: 5_600_000_000_000,
        net_egress_bps: 56_000_000_000,
    };

    // JobGroup claims K = 4 MIG units on an 8x H100 (max_mig_units = 7) host.
    let budget = JobGroupMigBudget::new(host, 8, 7, 4).unwrap();
    assert_eq!(budget.total_budget.cpu_millicores, 8_000);
    assert_eq!(budget.total_budget.memory_bytes, 40 * 1024 * 1024 * 1024);

    // Sandbox 1 takes 6,000 mCPU (3x single-unit share!) while Sandbox 2 takes 2,000 mCPU:
    // legal in a pooled same_host JobGroup because sum == 8,000 <= budget.
    let members = [
        HostResources {
            cpu_millicores: 6_000,
            memory_bytes: 10 * 1024 * 1024 * 1024,
            nvme_bytes: 100_000_000_000,
            net_egress_bps: 1_000_000_000,
        },
        HostResources {
            cpu_millicores: 2_000,
            memory_bytes: 30 * 1024 * 1024 * 1024,
            nvme_bytes: 200_000_000_000,
            net_egress_bps: 2_000_000_000,
        },
    ];
    let used = budget.validate_members(&members).unwrap();
    assert_eq!(used.cpu_millicores, 8_000);
    assert_eq!(used.memory_bytes, 40 * 1024 * 1024 * 1024);

    // Exceeding memory across the group fails closed.
    let mut over = members;
    over[1].memory_bytes += 1;
    assert!(matches!(
        budget.validate_members(&over),
        Err(MigBudgetError::MemoryCapExceeded { .. })
    ));
}

#[test]
fn mig_inventory_and_packing_prefer_tightest_sliced_card_and_preserve_whole_gpus() {
    // Card 0: H100 whole GPU (unoccupied) -> should be preserved!
    let gpu0 = sample_gpu(0, "NVIDIA H100 80GB HBM3", Some(0x2330), Vec::new());

    // Card 1: H100 sliced into 3x 1g.10gb (gi 1, 2, 3), 1 occupied -> 2 free configured units.
    let gpu1 = sample_gpu(
        1,
        "NVIDIA H100 80GB HBM3",
        Some(0x2330),
        vec![
            MigSlot {
                gi_id: 1,
                ci_id: 0,
                gi_cap: cap_node(11),
                ci_cap: cap_node(12),
            },
            MigSlot {
                gi_id: 2,
                ci_id: 0,
                gi_cap: cap_node(13),
                ci_cap: cap_node(14),
            },
            MigSlot {
                gi_id: 3,
                ci_id: 0,
                gi_cap: cap_node(15),
                ci_cap: cap_node(16),
            },
        ],
    );

    // Card 2: H100 sliced into 4x 1g.10gb (gi 1, 2, 3, 4), 0 occupied -> 4 free configured units.
    let gpu2 = sample_gpu(
        2,
        "NVIDIA H100 80GB HBM3",
        Some(0x2330),
        vec![
            MigSlot {
                gi_id: 1,
                ci_id: 0,
                gi_cap: cap_node(21),
                ci_cap: cap_node(22),
            },
            MigSlot {
                gi_id: 2,
                ci_id: 0,
                gi_cap: cap_node(23),
                ci_cap: cap_node(24),
            },
            MigSlot {
                gi_id: 3,
                ci_id: 0,
                gi_cap: cap_node(25),
                ci_cap: cap_node(26),
            },
            MigSlot {
                gi_id: 4,
                ci_id: 0,
                gi_cap: cap_node(27),
                ci_cap: cap_node(28),
            },
        ],
    );

    let host = NvidiaHost::from_parts_for_test(vec![gpu0, gpu1, gpu2], Vec::new());

    let details = vec![
        GpuSlotDetail {
            host_minor: 1,
            mig_gi_id: Some(1),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 1,
            mig_gi_id: Some(2),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 1,
            mig_gi_id: Some(3),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 2,
            mig_gi_id: Some(1),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 2,
            mig_gi_id: Some(2),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 2,
            mig_gi_id: Some(3),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
        GpuSlotDetail {
            host_minor: 2,
            mig_gi_id: Some(4),
            memory_mib: 10240,
            mig_profile: "1g.10gb".into(),
        },
    ];
    let mut occupied = BTreeSet::new();
    occupied.insert(GpuSlotKey::mig_slice(1, GpuUuid([0xA1; 16]), 1, 0));

    let overrides = BTreeMap::new();
    let inv = host.mig_inventory(&MigInventoryQuery {
        slot_details: &details,
        occupied_slots: &occupied,
        max_mig_units_overrides: &overrides,
    });

    assert_eq!(inv.schedulable_card_count(), 3);
    assert_eq!(inv.total_free_configured_mig_units(), 6);

    let c0 = inv.card(0).unwrap();
    assert_eq!(c0.mode, MigCardMode::WholeCard);
    assert_eq!(c0.max_mig_units, Some(7));
    assert_eq!(c0.total_remaining_units, 7);

    let c1 = inv.card(1).unwrap();
    assert_eq!(c1.mode, MigCardMode::Sliced);
    assert_eq!(c1.configured_units, 3);
    assert_eq!(c1.occupied_units, 1);
    assert_eq!(c1.free_configured_units, 2);
    assert_eq!(c1.unallocated_capacity_units, 4);
    assert_eq!(c1.total_remaining_units, 6);

    // Requesting 2 units (aggregate JobGroup packing) packs onto Card 1 (fewest free units: 2 < 4),
    // preserving whole Card 0.
    let pick2 = inv
        .select_mig_card(MigPlacementRequest {
            requested_units: 2,
            exclusive_gpu: false,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: true,
            require_single_fitting_slice: false,
        })
        .unwrap()
        .unwrap();
    assert_eq!(pick2.host_minor, 1);
    assert!(pick2.packed_on_existing_sliced_card);
    assert_eq!(pick2.available_units_before, 2);

    // Requiring a single 2g slice (`require_single_fitting_slice: true`) MUST NOT pick Card 1 or
    // Card 2 (which only hold 1g.10gb slices); when `allow_slicing_whole_card` is false, returns None.
    assert_eq!(
        inv.select_mig_card(MigPlacementRequest {
            requested_units: 2,
            exclusive_gpu: false,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: false,
            require_single_fitting_slice: true,
        })
        .unwrap(),
        None
    );

    // Requesting 3 units skips Card 1 (only 2 free configured) and packs onto Card 2 (4 free).
    let pick3 = inv
        .select_mig_card(MigPlacementRequest {
            requested_units: 3,
            exclusive_gpu: false,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: true,
            require_single_fitting_slice: false,
        })
        .unwrap()
        .unwrap();
    assert_eq!(pick3.host_minor, 2);
    assert!(pick3.packed_on_existing_sliced_card);

    // Requesting 7 units with allow_slicing_whole_card=true falls back to whole Card 0.
    let pick7 = inv
        .select_mig_card(MigPlacementRequest {
            requested_units: 7,
            exclusive_gpu: false,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: true,
            require_single_fitting_slice: true,
        })
        .unwrap()
        .unwrap();
    assert_eq!(pick7.host_minor, 0);
    assert!(!pick7.packed_on_existing_sliced_card);

    // exclusive_gpu / sensitive MUST refuse MIG packing and select whole Card 0 only.
    assert!(matches!(
        inv.select_mig_card(MigPlacementRequest {
            requested_units: 1,
            exclusive_gpu: true,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: true,
            require_single_fitting_slice: true,
        }),
        Err(MigBudgetError::ExclusiveOrSensitiveRequiresWholeCard)
    ));
    assert!(matches!(
        inv.select_mig_card(MigPlacementRequest {
            requested_units: 1,
            exclusive_gpu: false,
            sensitive: true,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: true,
            require_single_fitting_slice: true,
        }),
        Err(MigBudgetError::ExclusiveOrSensitiveRequiresWholeCard)
    ));
    assert_eq!(inv.select_whole_card(), Some(0));
}

#[test]
fn mig_inventory_fails_closed_when_slice_profile_missing_or_duplicate_gi() {
    let gpu = sample_gpu(
        0,
        "NVIDIA H100 80GB HBM3",
        Some(0x2330),
        vec![
            MigSlot {
                gi_id: 1,
                ci_id: 0,
                gi_cap: cap_node(11),
                ci_cap: cap_node(12),
            },
            MigSlot {
                gi_id: 1,
                ci_id: 1,
                gi_cap: cap_node(11),
                ci_cap: cap_node(13),
            },
        ],
    );
    let host = NvidiaHost::from_parts_for_test(vec![gpu], Vec::new());
    let details = vec![GpuSlotDetail {
        host_minor: 0,
        mig_gi_id: Some(1),
        memory_mib: 20480,
        mig_profile: "2g.20gb".into(),
    }];
    let occupied = BTreeSet::new();
    let overrides = BTreeMap::new();
    let inv = host.mig_inventory(&MigInventoryQuery {
        slot_details: &details,
        occupied_slots: &occupied,
        max_mig_units_overrides: &overrides,
    });
    let card = inv.card(0).unwrap();
    assert_eq!(card.mode, MigCardMode::Sliced);
    assert_eq!(card.configured_units, 2); // Not double-counted!
    assert!(card.has_unknown_slice_geometry); // Fail closed for ambiguous multi-CI GI!
    assert_eq!(
        inv.select_mig_card(MigPlacementRequest {
            requested_units: 1,
            exclusive_gpu: false,
            sensitive: false,
            allow_dynamic_slice_creation: false,
            allow_slicing_whole_card: false,
            require_single_fitting_slice: true,
        })
        .unwrap(),
        None
    );
}
