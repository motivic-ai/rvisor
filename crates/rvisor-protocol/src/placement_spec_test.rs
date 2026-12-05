use super::*;
use crate::GpuInterconnectTier;

#[test]
fn empty_placement_spec_roundtrips_and_reports_empty() {
    let spec = PlacementSpec::default();
    assert!(spec.is_empty());
    let encoded = spec.encode().expect("encode empty");
    assert_eq!(encoded, vec![PLACEMENT_SPEC_VERSION, 0]);
    let decoded = PlacementSpec::decode(&encoded).expect("decode empty");
    assert_eq!(decoded, spec);
}

#[test]
fn full_placement_spec_roundtrips() {
    let spec = PlacementSpec {
        gang_group_id: Some(0x1234_5678_9abc_def0),
        gang_rank: Some(2),
        gang_world_size: Some(8),
        gpu_affinity: Some(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvSwitch,
            require_same_az: true,
            require_same_nvlink_fabric: false,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 12,
        }),
        fallback_regions: vec![
            "us-east-1".to_owned(),
            "us-west-2".to_owned(),
            "eu-west-1".to_owned(),
        ],
        region_fallback: true,
        exact_gpu_class: Some("h100-sxm5-80gb".to_owned()),
        vivid_cpu_tag: None,
        vivid_machine_view_digest: None,
    };
    assert!(!spec.is_empty());
    let encoded = spec.encode().expect("encode full");
    assert!(encoded.len() <= MAX_PLACEMENT_SPEC_BYTES);
    let decoded = PlacementSpec::decode(&encoded).expect("decode full");
    assert_eq!(decoded, spec);
}

#[test]
fn rejects_unsupported_version_and_unknown_tag() {
    assert_eq!(
        PlacementSpec::decode(&[2, 0]),
        Err(WireError::UnsupportedVersion(2))
    );
    // Unknown tag 99
    assert_eq!(
        PlacementSpec::decode(&[PLACEMENT_SPEC_VERSION, 1, 99, 1, 0, 0]),
        Err(WireError::InvalidDiscriminant {
            field: "placement_spec.tag",
            value: 99,
        })
    );
}

#[test]
fn rejects_duplicate_or_out_of_order_tags() {
    // Duplicate TAG_GANG_GROUP_ID (tag 1 twice)
    let mut bytes = vec![PLACEMENT_SPEC_VERSION, 2];
    for _ in 0..2 {
        bytes.push(1);
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(&42u64.to_le_bytes());
    }
    assert_eq!(
        PlacementSpec::decode(&bytes),
        Err(WireError::InvalidField("placement_spec.tag_order"))
    );
}

#[test]
fn rejects_invalid_gang_rank_and_region_duplicates() {
    let bad_rank = PlacementSpec {
        gang_group_id: Some(7),
        gang_rank: Some(4),
        gang_world_size: Some(4),
        ..Default::default()
    };
    assert_eq!(
        bad_rank.encode(),
        Err(WireError::InvalidField("placement_spec.gang_rank"))
    );

    let dup_regions = PlacementSpec {
        fallback_regions: vec!["us-east-1".to_owned(), "us-east-1".to_owned()],
        region_fallback: true,
        ..Default::default()
    };
    assert_eq!(
        dup_regions.encode(),
        Err(WireError::InvalidField("placement_spec.fallback_regions"))
    );
}

#[test]
fn rejects_oversized_blob_and_trailing_bytes() {
    let oversized = vec![0u8; MAX_PLACEMENT_SPEC_BYTES + 1];
    assert_eq!(
        PlacementSpec::decode(&oversized),
        Err(WireError::InvalidField("placement_spec.max_bytes"))
    );

    let mut trailing = PlacementSpec::default().encode().unwrap();
    trailing.push(0xff);
    assert_eq!(
        PlacementSpec::decode(&trailing),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn placement_spec_vivid_cpu_tag_and_view_digest_roundtrip_and_validation() {
    let spec = PlacementSpec {
        vivid_cpu_tag: Some("intel-sapphire-rapids".to_owned()),
        vivid_machine_view_digest: Some([0xAB; 32]),
        ..PlacementSpec::default()
    };
    assert!(!spec.is_empty());
    let encoded = spec.encode().expect("encode vivid placement spec");
    let decoded = PlacementSpec::decode(&encoded).expect("decode vivid placement spec");
    assert_eq!(decoded, spec);

    let zero_digest = PlacementSpec {
        vivid_machine_view_digest: Some([0; 32]),
        ..PlacementSpec::default()
    };
    assert_eq!(
        zero_digest.encode(),
        Err(WireError::InvalidField(
            "placement_spec.vivid_machine_view_digest"
        ))
    );

    let bad_tag = PlacementSpec {
        vivid_cpu_tag: Some("Bad Tag!".to_owned()),
        ..PlacementSpec::default()
    };
    assert_eq!(
        bad_tag.encode(),
        Err(WireError::InvalidField("placement_spec.vivid_cpu_tag"))
    );
}
