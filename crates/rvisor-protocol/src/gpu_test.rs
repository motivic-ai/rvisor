use super::*;

#[test]
fn gpu_model_token_matching_avoids_false_positives() {
    assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "H100"));
    assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "h100-80gb"));
    assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "nvidia-h100"));
    assert!(gpu_model_matches("NVIDIA L4", "L4"));
    assert!(!gpu_model_matches("NVIDIA L40S", "L4"));
    assert!(!gpu_model_matches("NVIDIA A100-SXM4-80GB", "A10"));
    assert!(gpu_model_matches("NVIDIA A100-SXM4-80GB", "A100"));
    assert!(!gpu_model_matches("NVIDIA H100 80GB HBM3", ""));
}

#[test]
fn kind_constructor() {
    assert_eq!(GpuKind::new("H100-80GB").unwrap().as_str(), "h100-80gb");
    assert!(GpuKind::new("").is_err());
    assert!(GpuKind::new("12345678901234567").is_err());
    assert!(GpuKind::new("1234567890123456").is_ok());
}

#[test]
fn interconnect_tier_round_trip_and_ordering() {
    let tiers = [
        GpuInterconnectTier::None,
        GpuInterconnectTier::Pcie,
        GpuInterconnectTier::NvLink,
        GpuInterconnectTier::NvSwitch,
        GpuInterconnectTier::NvLinkFabric,
    ];
    for (idx, &tier) in tiers.iter().enumerate() {
        assert_eq!(GpuInterconnectTier::from_u8(tier as u8).unwrap(), tier);
        assert_eq!(GpuInterconnectTier::parse(tier.as_str()).unwrap(), tier);
        if idx > 0 {
            assert!(tiers[idx - 1] < tier);
        }
    }
    assert!(matches!(
        GpuInterconnectTier::from_u8(5),
        Err(WireError::InvalidDiscriminant { .. })
    ));
    assert!(GpuInterconnectTier::parse("infiniband").is_err());
}

#[test]
fn topology_summary_codec_and_validation() {
    let pcie = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::Pcie,
        flags: 0,
        numa_node_count: 1,
        nvlink_island_count: 0,
        max_nvlink_island_size: 0,
        min_nvlink_links_per_gpu: 0,
        fabric_domain_hash: 0,
    };
    let encoded = pcie.encode().unwrap();
    assert_eq!(encoded.len(), GpuTopologySummary::WIRE_LEN);
    assert_eq!(GpuTopologySummary::decode(&encoded).unwrap(), pcie);
    assert!(!pcie.has_fabric_domain());

    let fabric = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 18,
        fabric_domain_hash: 0xDEAD_BEEF_CAFE_BABE,
    };
    let encoded_f = fabric.encode().unwrap();
    assert_eq!(GpuTopologySummary::decode(&encoded_f).unwrap(), fabric);
    assert!(fabric.has_fabric_domain());

    // Reject unknown flag bits, hash/flag mismatch, and inconsistent NVLink counts.
    let mut bad_flags = encoded;
    bad_flags[1] = 1 << 7;
    assert!(GpuTopologySummary::decode(&bad_flags).is_err());

    let bad_hash = GpuTopologySummary {
        fabric_domain_hash: 1,
        ..pcie
    };
    assert!(bad_hash.encode().is_err());

    let bad_nvlink = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLink,
        flags: 0,
        numa_node_count: 2,
        nvlink_island_count: 0,
        max_nvlink_island_size: 0,
        min_nvlink_links_per_gpu: 0,
        fabric_domain_hash: 0,
    };
    assert!(bad_nvlink.encode().is_err());

    let bad_fabric_without_hash = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: 0,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 18,
        fabric_domain_hash: 0,
    };
    assert!(bad_fabric_without_hash.encode().is_err());

    // Reject non-fabric tiers advertising FLAG_HAS_FABRIC_DOMAIN + hash.
    let bad_pcie_with_fabric = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::Pcie,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        fabric_domain_hash: 0x1234_5678,
        ..pcie
    };
    assert!(bad_pcie_with_fabric.encode().is_err());

    // Reject FLAG_HAS_FABRIC_DOMAIN with zero hash, Pcie with non-zero NVLink counts,
    // and NvLink with island size < 2.
    let bad_flag_zero_hash = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        fabric_domain_hash: 0,
        ..pcie
    };
    assert!(bad_flag_zero_hash.encode().is_err());

    let bad_pcie_nvlink = GpuTopologySummary {
        nvlink_island_count: 1,
        ..pcie
    };
    assert!(bad_pcie_nvlink.encode().is_err());

    let bad_small_island = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLink,
        nvlink_island_count: 1,
        max_nvlink_island_size: 1,
        ..pcie
    };
    assert!(bad_small_island.encode().is_err());
    assert!(GpuTopologySummary::decode(&encoded[..10]).is_err());
}

#[test]
fn affinity_spec_codec_and_gang_matching() {
    let spec = GpuAffinitySpec {
        min_interconnect: GpuInterconnectTier::NvSwitch,
        require_same_az: true,
        require_same_nvlink_fabric: true,
        require_single_nvlink_island: true,
        min_nvlink_links_per_gpu: 12,
    };
    let encoded = spec.encode().unwrap();
    assert_eq!(encoded.len(), GpuAffinitySpec::WIRE_LEN);
    assert_eq!(GpuAffinitySpec::decode(&encoded).unwrap(), spec);

    let fabric_a = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 18,
        fabric_domain_hash: 0x1111_2222_3333_4444,
    };
    let fabric_b_same = fabric_a;
    let fabric_c_other = GpuTopologySummary {
        fabric_domain_hash: 0x9999_8888_7777_6666,
        ..fabric_a
    };
    let nvswitch_only = GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvSwitch,
        flags: 0,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 12,
        fabric_domain_hash: 0,
    };

    assert!(spec.matches_worker(&fabric_a, 0));
    assert!(spec.matches_worker(&fabric_a, 1));
    assert!(spec.matches_worker(&fabric_a, 8));
    assert!(!spec.matches_worker(&fabric_a, 16)); // exceeds single-island size 8
    assert!(!spec.matches_worker(&nvswitch_only, 8)); // missing multi-node fabric domain

    assert!(spec.compatible_pair(&fabric_a, &fabric_b_same, true));
    assert!(!spec.compatible_pair(&fabric_a, &fabric_b_same, false)); // different AZ
    assert!(!spec.compatible_pair(&fabric_a, &fabric_c_other, true)); // different fabric domain

    // Reject reserved flag bits and invalid `require_same_nvlink_fabric` with `None` tier.
    let mut bad_flags = encoded;
    bad_flags[1] = 1 << 5;
    assert!(GpuAffinitySpec::decode(&bad_flags).is_err());

    let bad_spec = GpuAffinitySpec {
        min_interconnect: GpuInterconnectTier::None,
        require_same_nvlink_fabric: true,
        ..GpuAffinitySpec::default()
    };
    assert!(bad_spec.encode().is_err());
    assert!(GpuAffinitySpec::decode(&encoded[..2]).is_err());
}
