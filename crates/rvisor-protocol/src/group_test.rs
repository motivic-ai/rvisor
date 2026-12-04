use super::*;
use crate::GpuInterconnectTier;

fn sample_spec() -> JobGroupSpec {
    JobGroupSpec {
        group_id: 42,
        name: "train-llama-8b".to_owned(),
        tenant_id: 7,
        world_size: 4,
        placement: GroupPlacementMode::Gang,
        locality: GroupLocality::SameAz,
        anti_affinity_host: true,
        fate_sharing: GroupFateSharing::TerminateGroup,
        gpu_affinity: GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvLinkFabric,
            require_same_az: true,
            require_same_nvlink_fabric: true,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 18,
        },
        mesh_id: group_mesh_id(42),
        master_port: DEFAULT_GROUP_MASTER_PORT,
    }
}

#[test]
fn job_group_spec_encode_decode_roundtrip() {
    let spec = sample_spec();
    let encoded = spec.encode().expect("valid spec encodes");
    let decoded = JobGroupSpec::decode(&encoded).expect("valid spec decodes");
    assert_eq!(decoded, spec);

    // Also test SameHost with world_size == 1 and anti_affinity_host == true (allowed for N=1).
    let mut single = JobGroupSpec::new(1, "pod-1", 9, 1);
    single.locality = GroupLocality::SameHost;
    single.anti_affinity_host = true;
    single.fate_sharing = GroupFateSharing::CheckpointRestart;
    let bytes = single.encode().expect("single-member spec encodes");
    assert_eq!(JobGroupSpec::decode(&bytes).unwrap(), single);
}

#[test]
fn job_group_spec_validation_rejects_invalid_fields() {
    let mut s = sample_spec();
    s.group_id = 0;
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    let mut s = sample_spec();
    s.world_size = 0;
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    let mut s = sample_spec();
    s.world_size = MAX_GROUP_WORLD_SIZE + 1;
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    for bad_name in [
        "",
        "-leading",
        "trailing-",
        "UpperCase",
        "has_underscore",
        "has.dot",
        &"a".repeat(MAX_GROUP_NAME_LEN + 1),
    ] {
        let mut s = sample_spec();
        s.name = bad_name.to_owned();
        assert!(
            matches!(s.validate(), Err(WireError::InvalidField(_))),
            "expected invalid name {bad_name:?} to fail"
        );
    }

    let mut s = sample_spec();
    s.locality = GroupLocality::SameHost;
    s.anti_affinity_host = true;
    s.world_size = 2;
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    let mut s = sample_spec();
    s.master_port = 0;
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    let mut s = sample_spec();
    s.mesh_id = 42; // missing MESH_ID_BIT
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));

    let mut s = sample_spec();
    s.gpu_affinity = GpuAffinitySpec {
        min_interconnect: GpuInterconnectTier::None,
        require_same_nvlink_fabric: true,
        ..Default::default()
    };
    assert!(matches!(s.validate(), Err(WireError::InvalidField(_))));
}

#[test]
fn job_group_spec_decode_rejects_corrupt_wire_inputs() {
    let valid = sample_spec().encode().unwrap();

    // Truncated header
    assert!(matches!(
        JobGroupSpec::decode(&valid[..10]),
        Err(WireError::BufferTooShort { .. })
    ));

    // Unsupported version
    let mut bad_ver = valid.clone();
    bad_ver[0] = JOB_GROUP_SPEC_VERSION + 1;
    assert!(matches!(
        JobGroupSpec::decode(&bad_ver),
        Err(WireError::UnsupportedVersion(_))
    ));

    // Reserved flag bit set
    let mut bad_flags = valid.clone();
    bad_flags[4] |= 0x80;
    assert!(matches!(
        JobGroupSpec::decode(&bad_flags),
        Err(WireError::NonZeroReserved(_))
    ));

    // Trailing byte
    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(matches!(
        JobGroupSpec::decode(&trailing),
        Err(WireError::TrailingBytes(1))
    ));

    // Invalid enum discriminant
    let mut bad_loc = valid.clone();
    bad_loc[2] = 9;
    assert!(matches!(
        JobGroupSpec::decode(&bad_loc),
        Err(WireError::InvalidDiscriminant { .. })
    ));
}

#[test]
fn rendezvous_env_and_mesh_helpers_match_spec() {
    assert_eq!(group_member_alias(0), "rank-0");
    assert_eq!(group_member_alias(7), "rank-7");
    assert_eq!(group_mesh_id(0x1234), MESH_ID_BIT | 0x1234);
    assert_eq!(group_mesh_id(MESH_ID_BIT | 99), MESH_ID_BIT | 99);
    assert_eq!(
        group_master_addr("train-job"),
        "rank-0.train-job.mesh.rvisor.internal"
    );

    let env = group_rendezvous_env(
        "group-0000000000000000001a",
        "train-job",
        2,
        4,
        DEFAULT_GROUP_MASTER_PORT,
    );
    assert_eq!(
        env,
        vec![
            (
                "RVISOR_GROUP_ID".to_owned(),
                "group-0000000000000000001a".to_owned()
            ),
            ("RVISOR_RANK".to_owned(), "2".to_owned()),
            ("RVISOR_WORLD_SIZE".to_owned(), "4".to_owned()),
            (
                "RVISOR_MASTER_ADDR".to_owned(),
                "rank-0.train-job.mesh.rvisor.internal".to_owned()
            ),
            ("RVISOR_MASTER_PORT".to_owned(), "29500".to_owned()),
        ]
    );
}

#[test]
fn enum_string_and_u8_roundtrips() {
    for mode in [GroupPlacementMode::Independent, GroupPlacementMode::Gang] {
        assert_eq!(GroupPlacementMode::from_u8(mode as u8).unwrap(), mode);
        assert_eq!(GroupPlacementMode::parse(mode.as_str()).unwrap(), mode);
    }
    for loc in [
        GroupLocality::None,
        GroupLocality::SameHost,
        GroupLocality::SameAz,
        GroupLocality::Spread,
    ] {
        assert_eq!(GroupLocality::from_u8(loc as u8).unwrap(), loc);
        assert_eq!(GroupLocality::parse(loc.as_str()).unwrap(), loc);
    }
    for fate in [
        GroupFateSharing::Independent,
        GroupFateSharing::TerminateGroup,
        GroupFateSharing::CheckpointRestart,
    ] {
        assert_eq!(GroupFateSharing::from_u8(fate as u8).unwrap(), fate);
        assert_eq!(GroupFateSharing::parse(fate.as_str()).unwrap(), fate);
    }
}
