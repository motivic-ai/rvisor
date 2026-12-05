use super::*;

#[test]
fn create_job_group_request_validates_invariants() {
    let base_sandbox = CreateSandboxRequest::new().with_image("pytorch:2.5");
    let valid = CreateJobGroupRequest::new("train-8x-h100", 8, base_sandbox.clone())
        .with_placement(GroupPlacementMode::Gang)
        .with_locality(GroupLocality::SameAz)
        .with_anti_affinity_host(true)
        .with_fate_sharing(GroupFateSharing::TerminateGroup)
        .with_gpu_affinity(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvLink,
            require_same_az: true,
            require_same_nvlink_fabric: false,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 4,
        });
    assert!(valid.validate().is_ok());
    let json = valid.to_json_string().unwrap();
    let parsed_req = parse_json(&json).unwrap();
    assert!(parsed_req.get("sandbox").is_none());
    assert_eq!(
        parsed_req.get("name").and_then(JsonValue::as_str),
        Some("train-8x-h100")
    );
    assert_eq!(
        parsed_req.get("image").and_then(JsonValue::as_str),
        Some("pytorch:2.5")
    );
    assert_eq!(
        parsed_req.get("world_size").and_then(JsonValue::as_u64),
        Some(8)
    );
    assert_eq!(
        parsed_req.get("placement").and_then(JsonValue::as_str),
        Some("gang")
    );
    assert_eq!(
        parsed_req.get("locality").and_then(JsonValue::as_str),
        Some("same_az")
    );
    assert_eq!(
        parsed_req
            .get("anti_affinity_host")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        parsed_req
            .get("gpu_affinity")
            .and_then(|v| v.get("min_interconnect"))
            .and_then(JsonValue::as_str),
        Some("nvlink")
    );

    // Invalid group name.
    let bad_name = CreateJobGroupRequest::new("-bad", 2, base_sandbox.clone());
    assert!(bad_name.validate().is_err());

    // Zero or excessive world_size.
    assert!(
        CreateJobGroupRequest::new("ok", 0, base_sandbox.clone())
            .validate()
            .is_err()
    );
    assert!(
        CreateJobGroupRequest::new("ok", MAX_GROUP_WORLD_SIZE + 1, base_sandbox.clone())
            .validate()
            .is_err()
    );

    // same_host + anti_affinity_host conflict when world_size > 1.
    let conflict = CreateJobGroupRequest::new("ok", 2, base_sandbox.clone())
        .with_locality(GroupLocality::SameHost)
        .with_anti_affinity_host(true);
    assert!(conflict.validate().is_err());

    // world_size == 1 does not conflict.
    let single = CreateJobGroupRequest::new("ok", 1, base_sandbox.clone())
        .with_locality(GroupLocality::SameHost)
        .with_anti_affinity_host(true);
    assert!(single.validate().is_ok());

    // master_port == 0 rejected.
    let zero_port = CreateJobGroupRequest::new("ok", 2, base_sandbox.clone()).with_master_port(0);
    assert!(zero_port.validate().is_err());

    // Invalid gpu_affinity (require_same_nvlink_fabric with min_interconnect == None).
    let bad_gpu =
        CreateJobGroupRequest::new("ok", 2, base_sandbox).with_gpu_affinity(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::None,
            require_same_nvlink_fabric: true,
            ..GpuAffinitySpec::default()
        });
    assert!(bad_gpu.validate().is_err());
}

#[test]
fn job_group_info_validates_group_id_and_roundtrips() {
    let group_id = "group-00000000000000000001";
    let job_id: JobId = "job-0000000000000001".parse().unwrap();
    let info = JobGroupInfo {
        id: group_id.to_owned(),
        name: "train".to_owned(),
        state: "running".to_owned(),
        world_size: 2,
        placement: GroupPlacementMode::Gang,
        locality: GroupLocality::SameAz,
        anti_affinity_host: true,
        fate_sharing: GroupFateSharing::TerminateGroup,
        gpu_affinity: Some(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvSwitch,
            require_same_az: true,
            require_same_nvlink_fabric: false,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 8,
        }),
        master_addr: group_master_addr("train"),
        master_port: DEFAULT_GROUP_MASTER_PORT,
        placed_region: Some("us-west-2".to_owned()),
        members: vec![JobGroupMember {
            rank: 0,
            job_id,
            alias: group_member_alias(0),
            state: "running".to_owned(),
            worker_id: Some(7),
            region: Some("us-west-2".to_owned()),
        }],
        created_unix_ms: 1_700_000_000_000,
        updated_unix_ms: 1_700_000_000_123,
    };

    let raw = info.to_json_string();
    assert!(raw.contains("\"alias\":\"rank-0\""));
    assert!(!raw.contains("\"mesh_alias\""));
    let parsed = JobGroupInfo::from_json_str(&raw).unwrap();
    assert_eq!(parsed, info);

    // Reject legacy `mesh_alias` without `alias`.
    let legacy_member = raw.replace("\"alias\":", "\"mesh_alias\":");
    assert!(JobGroupInfo::from_json_str(&legacy_member).is_err());

    // Reject non-group-* IDs.
    let bad_id_json = raw.replace(group_id, "job-0000000000000001");
    assert!(JobGroupInfo::from_json_str(&bad_id_json).is_err());

    // JobGroupListResponse uses `items` (zero `groups` compat shim).
    let list_resp = JobGroupListResponse {
        items: vec![info.clone()],
        next_cursor: Some("cur2".to_owned()),
    };
    let list_raw = list_resp.to_json_string();
    assert!(list_raw.contains("\"items\":["));
    assert!(!list_raw.contains("\"groups\""));
    assert_eq!(
        JobGroupListResponse::from_json_str(&list_raw).unwrap(),
        list_resp
    );
    assert!(JobGroupListResponse::from_json_str(&format!(r#"{{"groups":[{raw}]}}"#)).is_err());

    // DeleteJobGroupResponse roundtrip & validation.
    let del = DeleteJobGroupResponse {
        deleted: true,
        id: group_id.to_owned(),
    };
    assert_eq!(
        DeleteJobGroupResponse::from_json_str(&del.to_json_string()).unwrap(),
        del
    );
    assert!(DeleteJobGroupResponse::from_json_str(r#"{"deleted":true,"id":"bad-id"}"#).is_err());
}
