use rvisor_infra_autoscaler::cloud::{NoticeSource, SpotAction};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, CloudDriver, CloudError, FleetLaunchRequest, ManualClock, ProviderInstanceState,
};
use rvisor_infra_autoscaler::gcp_spot::{
    DEFAULT_AZURE_PREEMPT_NOTICE_MS, DEFAULT_GCP_PREEMPT_NOTICE_MS, GcpCredentials,
    GcpProvisioningModel, GcpSpotConfig, GcpSpotDriver, GcpTerminationAction,
    build_bulk_insert_body, build_delete_instance_path, parse_azure_scheduled_events,
    parse_bulk_insert_response, parse_gcp_preempted_metadata, parse_list_instances_response,
};
use rvisor_infra_autoscaler::json::parse_json;
use std::sync::Arc;

use crate::harness::{MockGceServer, MockReply, gcp_catalog, generous_quota};

#[test]
fn gcp_spot_driver_loopback_bulk_insert_describe_terminate_and_redaction() {
    let server = MockGceServer::start(vec![
        // 1. bulkInsert SPOT response
        MockReply::json(
            "200 OK",
            r#"{
                "name": "operation-bulk-1",
                "status": "DONE",
                "instances": [
                    {
                        "name": "rvisor-spot-001",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "https://www.googleapis.com/compute/v1/projects/rvisor-proj/zones/us-central1-a",
                        "status": "PROVISIONING",
                        "scheduling": {"provisioningModel": "SPOT"},
                        "labels": {"rvisor-cluster": "prod", "pool": "burst"}
                    },
                    {
                        "name": "rvisor-spot-002",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "https://www.googleapis.com/compute/v1/projects/rvisor-proj/zones/us-central1-a",
                        "status": "PROVISIONING",
                        "scheduling": {"provisioningModel": "SPOT"},
                        "labels": {"rvisor-cluster": "prod", "pool": "burst"}
                    }
                ]
            }"#,
        ),
        // 2. bulkInsert STANDARD response
        MockReply::json(
            "200 OK",
            r#"{
                "name": "operation-bulk-2",
                "status": "DONE",
                "instances": [
                    {
                        "name": "rvisor-std-001",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": {"provisioningModel": "STANDARD"}
                    }
                ]
            }"#,
        ),
        // 3. list_instances page 1 (with nextPageToken)
        MockReply::json(
            "200 OK",
            r#"{
                "items": [
                    {
                        "name": "rvisor-spot-001",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "zones/us-central1-a",
                        "status": "RUNNING",
                        "creationTimestamp": "2026-11-30T10:00:00Z",
                        "scheduling": {"provisioningModel": "SPOT"},
                        "labels": {"rvisor-cluster": "prod", "rvisor-worker-id": "w-101"}
                    }
                ],
                "nextPageToken": "page-2-tok"
            }"#,
        ),
        // 4. list_instances page 2
        MockReply::json(
            "200 OK",
            r#"{
                "items": [
                    {
                        "name": "rvisor-std-001",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": {"provisioningModel": "STANDARD"}
                    }
                ]
            }"#,
        ),
        // 5. delete instance
        MockReply::json("200 OK", r#"{"name": "op-del-1", "status": "DONE"}"#),
    ]);

    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let mut cfg = GcpSpotConfig::new(
        "rvisor-proj",
        "us-central1-a",
        "prod",
        gcp_catalog(),
        generous_quota(),
    );
    cfg.endpoint_url = Some(server.base_url());
    cfg.source_instance_template = Some("global/instanceTemplates/rvisor-worker-v1".to_owned());
    cfg.max_run_duration_secs = Some(3600);
    cfg.instance_termination_action = Some(GcpTerminationAction::Delete);
    cfg.labels.insert("pool".to_owned(), "burst".to_owned());

    let creds = GcpCredentials::new(
        "rvisor-proj",
        "us-central1-a",
        "ya29.top-secret-oauth-token",
    );
    // Credential redaction check on both GcpCredentials and GcpSpotDriver.
    assert!(!format!("{creds:?}").contains("top-secret-oauth-token"));
    assert!(format!("{creds:?}").contains("[REDACTED]"));

    let driver = GcpSpotDriver::new(cfg, creds, clock);
    assert!(!format!("{driver:?}").contains("top-secret-oauth-token"));
    assert_eq!(driver.provider(), "gcp");
    assert_eq!(driver.region(), "us-central1");

    // 1. Launch SPOT fleet
    let spot_res = driver
        .launch_fleet(&FleetLaunchRequest {
            target_count: 2,
            candidate_machine_types: vec!["n2-standard-8".to_owned()],
            capacity_type: CapacityType::Spot,
            region: "us-central1".to_owned(),
            idempotency_token: "tok-1".to_owned(),
        })
        .expect("spot bulkInsert succeeds");
    assert_eq!(spot_res.launched.len(), 2);
    assert_eq!(spot_res.launched[0].instance_id, "rvisor-spot-001");
    assert_eq!(spot_res.launched[0].capacity_type, CapacityType::Spot);
    assert_eq!(spot_res.launched[0].availability_zone, "us-central1-a");

    // Local spot quota was deducted (2 * 8 vCPUs = 16 vCPUs, 2 instances).
    let q_after_spot = driver.check_quota().unwrap();
    assert_eq!(q_after_spot.spot.remaining_instances, 30);
    assert_eq!(q_after_spot.spot.remaining_vcpus, 240);

    // 2. Launch STANDARD (OnDemand) fleet
    let std_res = driver
        .launch_fleet(&FleetLaunchRequest {
            target_count: 1,
            candidate_machine_types: vec!["n2-standard-8".to_owned()],
            capacity_type: CapacityType::OnDemand,
            region: "us-central1".to_owned(),
            idempotency_token: "tok-2".to_owned(),
        })
        .expect("standard bulkInsert succeeds");
    assert_eq!(std_res.launched.len(), 1);
    assert_eq!(std_res.launched[0].capacity_type, CapacityType::OnDemand);

    // 3. Describe / list instances across 2 pages
    let listed = driver
        .describe_instances()
        .expect("list_instances succeeds");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].instance_id, "rvisor-spot-001");
    assert_eq!(listed[0].worker_id.as_deref(), Some("w-101"));
    assert_eq!(listed[0].provider_state, ProviderInstanceState::Running);
    assert_eq!(listed[1].instance_id, "rvisor-std-001");

    // 4. Terminate one spot instance
    let terminated = driver
        .terminate_instances(&["rvisor-spot-001".to_owned()])
        .expect("terminate succeeds");
    assert_eq!(terminated, vec!["rvisor-spot-001".to_owned()]);
    let q_after_term = driver.check_quota().unwrap();
    assert_eq!(q_after_term.spot.remaining_instances, 31);
    assert_eq!(q_after_term.spot.remaining_vcpus, 248);

    // Verify wire payloads recorded by loopback server
    let reqs = server.recorded();
    assert_eq!(reqs.len(), 5);

    // Request 0: SPOT bulkInsert
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].path,
        "/compute/v1/projects/rvisor-proj/zones/us-central1-a/instances/bulkInsert"
    );
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer ya29.top-secret-oauth-token")
    );
    let body0 = parse_json(&reqs[0].body).expect("valid JSON");
    assert_eq!(body0.get("count").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(body0.get("minCount").and_then(|v| v.as_u64()), Some(1));
    let sched0 = body0
        .get("instanceProperties")
        .and_then(|v| v.get("scheduling"))
        .unwrap();
    assert_eq!(sched0.get_str("provisioningModel"), Some("SPOT"));
    assert_eq!(sched0.get_str("onHostMaintenance"), Some("TERMINATE"));
    assert_eq!(sched0.get_str("instanceTerminationAction"), Some("DELETE"));
    assert_eq!(
        sched0
            .get("maxRunDuration")
            .and_then(|v| v.get_str("seconds")),
        Some("3600")
    );

    // Request 1: STANDARD bulkInsert
    let body1 = parse_json(&reqs[1].body).expect("valid JSON");
    let sched1 = body1
        .get("instanceProperties")
        .and_then(|v| v.get("scheduling"))
        .unwrap();
    assert_eq!(sched1.get_str("provisioningModel"), Some("STANDARD"));

    // Request 4: DELETE instance
    assert_eq!(reqs[4].method, "DELETE");
    assert_eq!(
        reqs[4].path,
        build_delete_instance_path("rvisor-proj", "us-central1-a", "rvisor-spot-001")
    );
}

#[test]
fn gcp_bulk_insert_error_mapping_stockout_quota_and_rate_limit() {
    let server = MockGceServer::start(vec![
        // 1. ZONE_RESOURCE_POOL_EXHAUSTED -> CloudError::InsufficientCapacity
        MockReply::json(
            "404 Not Found",
            r#"{
                "error": {
                    "code": 404,
                    "message": "The zone 'us-central1-a' does not have enough resources available.",
                    "errors": [{
                        "reason": "ZONE_RESOURCE_POOL_EXHAUSTED",
                        "message": "Stockout in zone us-central1-a"
                    }]
                }
            }"#,
        ),
        // 2. QUOTA_EXCEEDED -> CloudError::QuotaExceeded
        MockReply::json(
            "403 Forbidden",
            r#"{
                "error": {
                    "code": 403,
                    "message": "Quota 'PREEMPTIBLE_CPUS' exceeded.",
                    "errors": [{
                        "reason": "QUOTA_EXCEEDED",
                        "message": "Quota 'PREEMPTIBLE_CPUS' exceeded. Limit: 24.0"
                    }]
                }
            }"#,
        ),
        // 3. HTTP 429 -> CloudError::RateLimited
        MockReply::json(
            "429 Too Many Requests",
            r#"{"error":{"code":429,"message":"Rate Limit Exceeded"}}"#,
        ),
    ]);

    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let mut cfg = GcpSpotConfig::new(
        "rvisor-proj",
        "us-central1-a",
        "prod",
        gcp_catalog(),
        generous_quota(),
    );
    cfg.endpoint_url = Some(server.base_url());
    let driver = GcpSpotDriver::new(
        cfg,
        GcpCredentials::new("rvisor-proj", "us-central1-a", "tok"),
        clock,
    );

    let req = FleetLaunchRequest {
        target_count: 4,
        candidate_machine_types: vec!["n2-standard-8".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "us-central1".to_owned(),
        idempotency_token: "err-test".to_owned(),
    };

    let err1 = driver.launch_fleet(&req).unwrap_err();
    assert!(
        matches!(err1, CloudError::InsufficientCapacity(_)),
        "expected InsufficientCapacity, got {err1:?}"
    );

    let err2 = driver.launch_fleet(&req).unwrap_err();
    assert!(
        matches!(
            err2,
            CloudError::QuotaExceeded {
                capacity_type: CapacityType::Spot,
                requested: 4,
                available: 0
            }
        ),
        "expected QuotaExceeded, got {err2:?}"
    );

    let err3 = driver.launch_fleet(&req).unwrap_err();
    assert!(
        matches!(err3, CloudError::RateLimited(_)),
        "expected RateLimited, got {err3:?}"
    );

    // Also verify pure parser directly on STOCKOUT and parse_list_instances_response.
    let stockout = parse_bulk_insert_response(
        503,
        r#"{"error":{"errors":[{"code":"STOCKOUT","message":"no capacity"}]}}"#,
    )
    .unwrap_err();
    assert!(matches!(stockout, CloudError::InsufficientCapacity(_)));

    let list = parse_list_instances_response(r#"{"items":[]}"#).unwrap();
    assert!(list.is_empty());

    // Pure body builder check with machine_type_map
    let mut map_cfg =
        GcpSpotConfig::new("p", "us-central1-a", "c", gcp_catalog(), generous_quota());
    map_cfg.provisioning_model = GcpProvisioningModel::Spot;
    map_cfg
        .machine_type_map
        .insert("c7g.2xlarge".to_owned(), "c3-standard-8".to_owned());
    let mapped_body = build_bulk_insert_body(
        &map_cfg,
        &FleetLaunchRequest {
            target_count: 3,
            candidate_machine_types: vec!["c7g.2xlarge".to_owned()],
            capacity_type: CapacityType::Spot,
            region: "us-central1".to_owned(),
            idempotency_token: String::new(),
        },
    );
    let parsed = parse_json(&mapped_body).unwrap();
    assert_eq!(
        parsed
            .get("instanceProperties")
            .and_then(|v| v.get_str("machineType")),
        Some("c3-standard-8")
    );
}

// ============================================================================
// 2. Multi-Cloud Metadata Preemption Parsers (GCP & Azure)
// ============================================================================

#[test]
fn metadata_preemption_parsers_gcp_and_azure() {
    let now_ms = 1_700_000_000_000u64;

    // GCP preempted metadata: TRUE -> notice with default 30s window when 0 passed
    let gcp_notice = parse_gcp_preempted_metadata("TRUE\n", now_ms, 0).expect("TRUE yields notice");
    assert_eq!(gcp_notice.source, NoticeSource::GcpMetadata);
    assert_eq!(gcp_notice.action, SpotAction::Terminate);
    assert_eq!(gcp_notice.detected_at_unix_ms, now_ms);
    assert_eq!(
        gcp_notice.deadline_unix_ms,
        now_ms + DEFAULT_GCP_PREEMPT_NOTICE_MS
    );

    // Custom notice window
    let gcp_custom = parse_gcp_preempted_metadata("true", now_ms, 45_000).unwrap();
    assert_eq!(gcp_custom.deadline_unix_ms, now_ms + 45_000);

    // FALSE / empty -> None
    assert!(parse_gcp_preempted_metadata("FALSE", now_ms, 30_000).is_none());
    assert!(parse_gcp_preempted_metadata("false\n", now_ms, 30_000).is_none());
    assert!(parse_gcp_preempted_metadata("", now_ms, 30_000).is_none());

    // Azure Scheduled Events JSON: Preempt + Terminate kept, Freeze & Reboot ignored
    let azure_payload = r#"{
        "DocumentIncarnation": 7,
        "Events": [
            {
                "EventId": "evt-freeze-1",
                "EventType": "Freeze",
                "ResourceType": "VirtualMachine",
                "Resources": ["vm-ignored"],
                "NotBefore": "Mon, 19 Sep 2016 18:29:47 GMT"
            },
            {
                "EventId": "evt-preempt-1",
                "EventType": "Preempt",
                "ResourceType": "VirtualMachine",
                "Resources": ["vm-spot-1", "vm-spot-2"],
                "NotBefore": "Mon, 19 Sep 2016 18:29:47 GMT"
            },
            {
                "EventId": "evt-term-1",
                "EventType": "Terminate",
                "ResourceType": "VirtualMachine",
                "Resources": ["vm-spot-3"],
                "NotBefore": ""
            },
            {
                "EventId": "evt-reboot-1",
                "EventType": "Reboot",
                "ResourceType": "VirtualMachine",
                "Resources": ["vm-reboot"]
            }
        ]
    }"#;

    let notices = parse_azure_scheduled_events(azure_payload, now_ms);
    assert_eq!(notices.len(), 3);
    assert_eq!(notices[0].instance_id.as_str(), "vm-spot-1");
    assert_eq!(notices[0].deadline_unix_ms, 1_474_309_787_000);
    assert_eq!(notices[0].source, NoticeSource::AzureScheduledEvents);
    assert_eq!(notices[0].action, SpotAction::Terminate);

    assert_eq!(notices[1].instance_id.as_str(), "vm-spot-2");
    assert_eq!(notices[1].deadline_unix_ms, 1_474_309_787_000);

    // Missing/empty NotBefore defaults to now_ms + 30s
    assert_eq!(notices[2].instance_id.as_str(), "vm-spot-3");
    assert_eq!(
        notices[2].deadline_unix_ms,
        now_ms + DEFAULT_AZURE_PREEMPT_NOTICE_MS
    );
}

// ============================================================================
// 3. BurstingCloudRouter Integration Tests
// ============================================================================
