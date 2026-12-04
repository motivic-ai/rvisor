use super::*;

fn h100_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

fn h100_mig_1g10gb(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 10_240,
            driver_version: "580.105.08".into(),
            mig_profile: "1g.10gb".into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

fn l4_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x27b8,
            memory_mib: 23_034,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA L4".into(),
        count,
    }
}

#[test]
fn interner_deduplicates_identical_classes() {
    let mut interner = GpuClassInterner::new();
    assert!(interner.is_empty());

    let c1 = h100_whole(4).class;
    let c2 = h100_mig_1g10gb(7).class;
    let id1 = interner.intern(&c1);
    let id1_again = interner.intern(&c1);
    let id2 = interner.intern(&c2);

    assert_eq!(id1, id1_again);
    assert_ne!(id1, id2);
    assert_eq!(interner.len(), 2);
    assert_eq!(interner.get(id1), Some(&c1));
    assert_eq!(interner.get(id2), Some(&c2));
    assert_eq!(interner.id_of(&c1), Some(id1));
}

#[test]
fn requirement_matching_handles_whole_card_mig_vram_checkpoint_and_legacy_count() {
    let slots = vec![h100_mig_1g10gb(7), h100_whole(2)];

    // Whole-card H100 with checkpointing & >= 80 GiB VRAM matches.
    let req_whole = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 2,
    })
    .with_min_memory_mib(80_000)
    .whole_card_only()
    .with_require_checkpointable(true);
    assert!(req_whole.matches_inventory(3, &slots));

    // Asking for 3 whole cards fails (only 2 whole cards available, even though 7 MIG slices exist).
    let mut req_3_whole = req_whole.clone();
    req_3_whole.count = 3;
    assert!(!req_3_whole.matches_inventory(3, &slots));

    // Asking for MIG 1g.10gb x 4 succeeds when checkpointability is not required.
    let req_mig = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 4,
    })
    .with_mig_profile("1g.10gb");
    assert!(req_mig.matches_inventory(3, &slots));

    // MIG slices are non-checkpointable.
    assert!(
        !req_mig
            .clone()
            .with_require_checkpointable(true)
            .matches_inventory(3, &slots)
    );

    // L4 does not match H100 worker.
    let req_l4 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "L4".into(),
        count: 1,
    });
    assert!(!req_l4.matches_inventory(3, &slots));
    assert!(req_l4.matches_inventory(1, &[l4_whole(1)]));

    // Legacy worker (empty gpu_classes, gpu_count = 4):
    // - count-only requirement succeeds
    assert!(GpuClassRequirement::count_only(4).matches_inventory(4, &[]));
    assert!(!GpuClassRequirement::count_only(5).matches_inventory(4, &[]));
    // - model-specific requirement fails when gpu_classes is empty
    assert!(!req_l4.matches_inventory(4, &[]));
    // - non-GPU requirement always matches
    assert!(GpuClassRequirement::count_only(0).matches_inventory(0, &[]));
}

#[test]
fn exact_class_requirement_matches_only_identical_class_and_rejects_legacy() {
    let mut h100_old_driver = h100_whole(4);
    h100_old_driver.class.driver_version = "570.124.06".into();
    let mut h100_half_vram = h100_whole(4);
    h100_half_vram.class.memory_mib = 40_960;

    let target = h100_whole(4).class;
    let req = GpuClassRequirement::exact(target.clone(), 2);
    assert!(!req.is_count_only());
    assert!(!req.require_checkpointable);

    assert!(req.matches_inventory(4, &[h100_whole(2)]));
    assert!(!req.matches_inventory(4, &[h100_whole(1), h100_whole(1)]));
    assert!(!req.matches_inventory(4, &[h100_whole(1), h100_mig_1g10gb(7)]));
    assert!(!req.matches_inventory(4, &[h100_old_driver]));
    assert!(!req.matches_inventory(4, &[h100_half_vram]));
    assert!(!req.matches_inventory(4, &[h100_mig_1g10gb(7)]));
    assert!(!req.matches_inventory(4, &[]));

    let mig_req = GpuClassRequirement::exact(h100_mig_1g10gb(1).class, 4);
    assert!(mig_req.matches_inventory(1, &[h100_mig_1g10gb(7)]));
    assert!(!mig_req.matches_inventory(4, &[h100_whole(4)]));
}
