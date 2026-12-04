use super::*;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobId, JobKind,
    JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
};

fn dummy_create_request() -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id: 1,
        request_id: [0u8; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0u8; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 0,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn absent_constraints_return_none_and_reject_legacy_cpu_memory() {
    let parsed = parse_scheduling_constraints_str(r#"{"image":"ubuntu"}"#).expect("empty payload");
    assert!(parsed.is_none());
    assert!(parse_scheduling_constraints_str(r#"{"cpu_millis":500}"#).is_err());
    assert!(parse_scheduling_constraints_str(r#"{"memory_mib":256}"#).is_err());
}

#[test]
fn parses_full_constraints_and_flat_limits() {
    let parsed = parse_scheduling_constraints_str(
        r#"{
            "arch": "aarch64",
            "os": "linux",
            "cpu_caps": ["neon", "sve2"],
            "cpu_perf": 1.5,
            "cpu_class": "graviton4",
            "gpu": {"kind": "h100", "count": 2},
            "region": "us-west",
            "vcpus": 0.25,
            "vcpus_limit": 1.5,
            "ram_mib": 256,
            "ram_mib_limit": 2048,
            "disk_mib": 20480,
            "sensitive": false
        }"#,
    )
    .expect("valid constraints")
    .expect("some constraints");

    assert_eq!(parsed.arch, Some(GuestArch::Aarch64));
    assert_eq!(parsed.os, GuestOs::Linux);
    assert_eq!(parsed.cpu_caps, vec!["neon", "sve2"]);
    assert_eq!(parsed.cpu_perf, Some(150));
    assert_eq!(parsed.cpu_class.as_deref(), Some("graviton4"));
    assert_eq!(
        parsed.gpu,
        Some(GpuRequirement {
            kind: "h100".into(),
            count: 2
        })
    );
    assert_eq!(parsed.region.as_deref(), Some("us-west"));
    assert_eq!(parsed.vcpus_millis, ResourceRange::burstable(250, 1500));
    assert_eq!(parsed.ram_mib, ResourceRange::burstable(256, 2048));
    assert_eq!(parsed.disk_mib, 20_480);
    assert!(!parsed.sensitive);

    let mut req = dummy_create_request();
    apply_constraints_to_create_request(&parsed, &mut req).expect("apply");
    assert_eq!(req.gpu_count, 2);
    assert_eq!(req.gpu_kind.as_str(), "h100");
    assert_eq!(req.cpu_millis, 250);
    assert_eq!(req.memory_mib, 256);
    assert!(!req.flags.is_sensitive());
}

#[test]
fn gpu_constraint_requires_supported_runtime_kind_and_length() {
    let error =
        parse_scheduling_constraints_str(r#"{"gpu":{"kind":"12345678901234567","count":1}}"#)
            .unwrap_err();
    assert!(
        error.contains("gpu.kind") && error.contains("16"),
        "{error}"
    );
    let constraints = parse_scheduling_constraints_str(r#"{"gpu":{"kind":"L40S","count":1}}"#)
        .unwrap()
        .unwrap();
    let mut req = dummy_create_request();
    for runtime in [
        rvisor_protocol::JobRuntime::Bare,
        rvisor_protocol::JobRuntime::Vivid,
    ] {
        req.runtime = runtime;
        assert!(
            apply_constraints_to_create_request(&constraints, &mut req)
                .unwrap_err()
                .contains("gpu")
        );
    }
    req.runtime = rvisor_protocol::JobRuntime::Rvisor;
    for kind in [
        rvisor_protocol::JobKind::ImageBuild,
        rvisor_protocol::JobKind::Workflow,
    ] {
        req.kind = kind;
        assert!(
            apply_constraints_to_create_request(&constraints, &mut req)
                .unwrap_err()
                .contains("gpu")
        );
    }
    req.kind = rvisor_protocol::JobKind::Function;
    apply_constraints_to_create_request(&constraints, &mut req).unwrap();
    assert_eq!((req.gpu_count, req.gpu_kind.as_str()), (1, "l40s"));
    apply_constraints_to_create_request(&JobSchedulingConstraints::default(), &mut req).unwrap();
    assert_eq!((req.gpu_count, req.gpu_kind.as_str()), (0, ""));
}

#[test]
fn rejects_sensitive_burstable_and_conflicts() {
    assert!(
        parse_scheduling_constraints_str(
            r#"{"vcpus":{"requested":0.25,"limit":1.0},"sensitive":true}"#
        )
        .is_err()
    );
    assert!(
        parse_scheduling_constraints_str(
            r#"{"ram_mib":{"requested":256,"limit":512},"sensitive":true}"#
        )
        .is_err()
    );
    assert!(parse_scheduling_constraints_str(r#"{"vcpus":0.5,"cpu_millis":500}"#).is_err());
    assert!(parse_scheduling_constraints_str(r#"{"ram_mib":512,"memory_mib":512}"#).is_err());
    assert!(
        parse_scheduling_constraints_str(
            r#"{"vcpus":{"requested":0.5,"limit":1.0},"vcpus_limit":2.0}"#
        )
        .is_err()
    );
    assert!(
        parse_scheduling_constraints_str(
            r#"{"ram_mib":{"requested":256,"limit":512},"ram_mib_limit":1024}"#
        )
        .is_err()
    );
}

#[test]
fn apply_sets_sensitive_flag_and_bounds_checks_ram() {
    let mut c = JobSchedulingConstraints {
        sensitive: true,
        vcpus_millis: ResourceRange::fixed(125),
        ram_mib: ResourceRange::fixed(256),
        ..Default::default()
    };
    let mut req = dummy_create_request();
    apply_constraints_to_create_request(&c, &mut req).expect("apply");
    assert!(req.flags.is_sensitive());
    assert_eq!(req.cpu_millis, 125);
    assert_eq!(req.memory_mib, 256);

    c.ram_mib = ResourceRange::fixed(u64::from(u32::MAX) + 1);
    assert!(apply_constraints_to_create_request(&c, &mut req).is_err());
}
