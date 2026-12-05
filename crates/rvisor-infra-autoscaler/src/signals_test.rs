use super::*;

#[test]
fn locality_tier_ordering_matches_vpc_az_region() {
    let src = Locality::new("us-east-1", "us-east-1a", "vpc-1");
    let same_vpc_same_az = Locality::new("us-east-1", "us-east-1a", "vpc-1");
    let same_vpc_diff_az = Locality::new("us-east-1", "us-east-1b", "vpc-1");
    let diff_vpc_same_az = Locality::new("us-east-1", "us-east-1a", "vpc-2");
    let same_region = Locality::new("us-east-1", "us-east-1b", "vpc-2");
    let remote = Locality::new("us-west-2", "us-west-2a", "vpc-9");

    assert_eq!(
        src.tier_relative_to(&same_vpc_same_az),
        LocalityTier::SameVpc
    );
    assert_eq!(
        src.tier_relative_to(&same_vpc_diff_az),
        LocalityTier::SameVpc
    );
    assert!(src.same_az_as(&same_vpc_same_az));
    assert!(!src.same_az_as(&same_vpc_diff_az));
    assert_eq!(
        src.tier_relative_to(&diff_vpc_same_az),
        LocalityTier::SameAz
    );
    assert_eq!(src.tier_relative_to(&same_region), LocalityTier::SameRegion);
    assert_eq!(src.tier_relative_to(&remote), LocalityTier::RemoteRegion);
    assert!(LocalityTier::SameVpc < LocalityTier::SameAz);
    assert!(LocalityTier::SameAz < LocalityTier::SameRegion);
    assert!(LocalityTier::SameRegion < LocalityTier::RemoteRegion);
}

#[test]
fn capacity_pool_enforces_on_demand_separation() {
    assert!(CapacityPool::OnDemand.accepts_tier(JobTier::OnDemand));
    assert!(CapacityPool::OnDemand.accepts_tier(JobTier::Spot));
    assert!(CapacityPool::Spot.accepts_tier(JobTier::Spot));
    assert!(!CapacityPool::Spot.accepts_tier(JobTier::OnDemand));
}

#[test]
fn gpu_class_spec_and_hardware_profile_match_whole_card_mig_and_empty() {
    use rvisor_protocol::GpuClass;

    let make_probe = |gpu_count: u16, gpu_classes: Vec<GpuSlotClass>| HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x22; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };

    let h100_whole = GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count: 8,
    };
    let h100_mig = GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 10_240,
            driver_version: "580.105.08".into(),
            mig_profile: "1g.10gb".into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count: 7,
    };
    let l4_whole = GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x27b8,
            memory_mib: 23_034,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA L4".into(),
        count: 4,
    };

    // Whole-card GPUs are checkpointable; MIG slices are non-checkpointable.
    let specs = GpuClassSpec::from_gpu_slot_classes(&[h100_mig.clone(), h100_whole.clone()]);
    assert_eq!(specs.len(), 2);
    assert!(!specs[0].checkpoint_supported);
    assert_eq!(specs[0].model, "NVIDIA H100 80GB HBM3 (1g.10gb)");
    assert_eq!(specs[0].count, 7);
    assert!(specs[1].checkpoint_supported);
    assert_eq!(specs[1].model, "NVIDIA H100 80GB HBM3");
    assert_eq!(specs[1].count, 8);

    // HardwareProfile::matches_probe enforces model, count, and checkpointability.
    let h100_profile = HardwareProfile::new(
        HostArch::X86_64,
        true,
        Some(GpuClassSpec::new("H100-80GB", 8, true)),
    );
    let probe_h100 = make_probe(8, vec![h100_whole.clone()]);
    let probe_mig_only = make_probe(1, vec![h100_mig.clone()]);
    let probe_l4 = make_probe(4, vec![l4_whole]);
    let probe_cpu = make_probe(0, Vec::new());
    let probe_legacy_gpu = make_probe(8, Vec::new());

    assert!(h100_profile.matches_probe(&probe_h100));
    assert!(!h100_profile.matches_probe(&probe_mig_only));
    assert!(!h100_profile.matches_probe(&probe_l4));
    assert!(!h100_profile.matches_probe(&probe_cpu));
    // Legacy probe without gpu_classes falls back to gpu_count equality.
    assert!(h100_profile.matches_probe(&probe_legacy_gpu));

    // CPU profile rejects probes with gpu_classes.
    let cpu_profile = HardwareProfile::new(HostArch::X86_64, true, None);
    assert!(cpu_profile.matches_probe(&probe_cpu));
    assert!(!cpu_profile.matches_probe(&probe_h100));

    // HardwareProfile::from_probe derives whole-card / MIG / CPU profiles cleanly.
    let derived_h100 = HardwareProfile::from_probe(&probe_h100).unwrap();
    assert_eq!(
        derived_h100.gpu,
        Some(GpuClassSpec::new("NVIDIA H100 80GB HBM3", 8, true))
    );
    let derived_mig = HardwareProfile::from_probe(&probe_mig_only).unwrap();
    assert_eq!(
        derived_mig.gpu,
        Some(GpuClassSpec::new(
            "NVIDIA H100 80GB HBM3 (1g.10gb)",
            7,
            false
        ))
    );
    assert_eq!(HardwareProfile::from_probe(&probe_legacy_gpu), None);
}
