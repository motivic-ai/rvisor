use rvisor_infra_autoscaler::azure_spot::{AzureAuthConfig, AzureSpotDriver};
use rvisor_infra_autoscaler::bursting::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, FleetLaunchRequest, ManualClock,
    ProviderInstanceState, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::gcp_spot::{
    GcpCredentials, GcpHttpResponse, GcpSpotConfig, GcpSpotDriver,
};
use rvisor_infra_autoscaler::json::parse_json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::harness::{
    MockAwsDriver, MockAzureTransport, MockGcpTransport, aws_catalog, default_azure_config,
    gcp_catalog, generous_quota, json_resp,
};

#[test]
fn three_cloud_bursting_failover_aws_to_gcp_partial_to_azure_and_routed_terminate() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_730_000_000_000));

    // Tier 1: AWS returns InsufficientCapacity on launch, has 1 pre-existing instance.
    let aws_terminated = Arc::new(Mutex::new(Vec::new()));
    let aws_driver = MockAwsDriver::failing_capacity("us-east-1", Arc::clone(&aws_terminated));
    aws_driver.insert_instance(CloudInstance {
        instance_id: "i-aws-existing-1".to_owned(),
        machine_type: "c7g.2xlarge".to_owned(),
        capacity_type: CapacityType::Spot,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1a".to_owned(),
        provider_state: ProviderInstanceState::Running,
        launched_at_unix_ms: 1_730_000_000_000,
        worker_id: None,
        labels: BTreeMap::new(),
    });

    // Tier 2: GCP GcpSpotDriver partial-fills 2 of 5 requested instances.
    let gcp_transport = MockGcpTransport::new(vec![
        // launch_fleet (bulkInsert) -> 2 instances
        GcpHttpResponse {
            status_code: 200,
            body: r#"{
                "instances": [
                    {
                        "name": "gcp-spot-1",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "projects/p/zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": { "provisioningModel": "SPOT" }
                    },
                    {
                        "name": "gcp-spot-2",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "projects/p/zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": { "provisioningModel": "SPOT" }
                    }
                ]
            }"#
            .to_owned(),
        },
        // list_instances
        GcpHttpResponse {
            status_code: 200,
            body: r#"{
                "items": [
                    {
                        "name": "gcp-spot-1",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "projects/p/zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": { "provisioningModel": "SPOT" }
                    },
                    {
                        "name": "gcp-spot-2",
                        "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                        "zone": "projects/p/zones/us-central1-a",
                        "status": "RUNNING",
                        "scheduling": { "provisioningModel": "SPOT" }
                    }
                ]
            }"#
            .to_owned(),
        },
        // terminate_instances for gcp-spot-1
        GcpHttpResponse {
            status_code: 200,
            body: r#"{"status":"DONE"}"#.to_owned(),
        },
    ]);
    let gcp_cfg = GcpSpotConfig::new(
        "rvisor-prod",
        "us-central1-a",
        "prod-east",
        gcp_catalog(),
        generous_quota(),
    );
    let gcp_driver = GcpSpotDriver::with_transport(
        gcp_cfg,
        GcpCredentials::new("rvisor-prod", "us-central1-a", "gcp-tok"),
        Arc::clone(&clock),
        gcp_transport.clone(),
    );

    // Tier 3: Azure AzureSpotDriver fulfills the remaining 3 instances!
    let azure_transport = MockAzureTransport::new(vec![
        // launch_fleet (PUT VMSS for remaining 3)
        json_resp(
            200,
            r#"{
                "name": "rvisor-burst-5-t2",
                "location": "eastus",
                "zones": ["1", "2"],
                "sku": { "name": "Standard_D8s_v5", "capacity": 3 },
                "properties": {
                    "provisioningState": "Succeeded",
                    "virtualMachineProfile": { "priority": "Spot" }
                },
                "tags": { "rvisor-cluster": "prod-east" }
            }"#,
        ),
        // list_instances
        json_resp(
            200,
            r#"{
                "value": [
                    {
                        "name": "rvisor-burst-5-t2/0",
                        "location": "eastus",
                        "zones": ["1"],
                        "properties": {
                            "priority": "Spot",
                            "provisioningState": "Succeeded",
                            "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                        },
                        "tags": { "rvisor-cluster": "prod-east" }
                    },
                    {
                        "name": "rvisor-burst-5-t2/1",
                        "location": "eastus",
                        "zones": ["2"],
                        "properties": {
                            "priority": "Spot",
                            "provisioningState": "Succeeded",
                            "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                        },
                        "tags": { "rvisor-cluster": "prod-east" }
                    },
                    {
                        "name": "rvisor-burst-5-t2/2",
                        "location": "eastus",
                        "zones": ["1"],
                        "properties": {
                            "priority": "Spot",
                            "provisioningState": "Succeeded",
                            "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                        },
                        "tags": { "rvisor-cluster": "prod-east" }
                    }
                ]
            }"#,
        ),
        // terminate_instances for rvisor-burst-5-t2/1
        json_resp(202, ""),
    ]);
    let azure_driver = AzureSpotDriver::with_transport(
        default_azure_config(AzureAuthConfig::static_bearer("az-tok")),
        Arc::clone(&clock),
        azure_transport.clone(),
    );

    let router = BurstingCloudRouter::new(
        "global-east",
        vec![
            BurstTierConfig {
                name: "aws-spot".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 29,
                priority: 1,
                driver: Box::new(aws_driver),
            },
            BurstTierConfig {
                name: "gcp-spot".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 34,
                priority: 2,
                driver: Box::new(gcp_driver),
            },
            BurstTierConfig {
                name: "azure-spot".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 36,
                priority: 3,
                driver: Box::new(azure_driver),
            },
        ],
        BurstingPolicy::default(),
        clock,
    );

    // Launch 5 instances: AWS ICE -> GCP 2 -> Azure 3.
    let res = router
        .launch_fleet(&FleetLaunchRequest {
            target_count: 5,
            candidate_machine_types: vec!["c7g.2xlarge".to_owned()],
            capacity_type: CapacityType::Spot,
            region: "global-east".to_owned(),
            idempotency_token: "burst-5".to_owned(),
        })
        .expect("3-cloud spillover should fulfill all 5 instances");

    assert_eq!(res.launched.len(), 5);
    let ids: Vec<&str> = res
        .launched
        .iter()
        .map(|i| i.instance_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "gcp-spot-1",
            "gcp-spot-2",
            "rvisor-burst-5-t2/0",
            "rvisor-burst-5-t2/1",
            "rvisor-burst-5-t2/2",
        ]
    );

    // Verify stats across all 3 tiers.
    let stats = router.stats();
    assert_eq!(
        stats.tier_by_name("aws-spot").unwrap().capacity_fallbacks,
        1
    );
    assert_eq!(stats.tier_by_name("gcp-spot").unwrap().launched, 2);
    assert_eq!(stats.tier_by_name("azure-spot").unwrap().launched, 3);
    assert!(router.tier_in_cooldown(0));
    assert!(!router.tier_in_cooldown(2));

    // Verify Azure PUT requested exactly the remaining 3 instances.
    let az_launch_req = &azure_transport.recorded()[0];
    let az_launch_json = parse_json(az_launch_req.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        az_launch_json
            .get("sku")
            .and_then(|s| s.get("capacity"))
            .and_then(|v| v.as_u64()),
        Some(3)
    );

    // list_instances aggregates across AWS (1) + GCP (2) + Azure (3) = 6.
    let all_instances = router
        .list_instances()
        .expect("list_instances across 3 clouds");
    assert_eq!(all_instances.len(), 6);

    // terminate_instances routes one instance to each of AWS, GCP, and Azure!
    let terminated = router
        .terminate_instances(&[
            "i-aws-existing-1".to_owned(),
            "gcp-spot-1".to_owned(),
            "rvisor-burst-5-t2/1".to_owned(),
        ])
        .expect("routed termination across 3 clouds ok");
    assert_eq!(terminated.len(), 3);
    assert!(terminated.contains(&"i-aws-existing-1".to_owned()));
    assert!(terminated.contains(&"gcp-spot-1".to_owned()));
    assert!(terminated.contains(&"rvisor-burst-5-t2/1".to_owned()));

    // Verify each cloud driver received ONLY its own instance deletion.
    assert_eq!(
        *aws_terminated.lock().unwrap(),
        vec!["i-aws-existing-1".to_owned()]
    );
    let gcp_deletes: Vec<_> = gcp_transport
        .recorded()
        .into_iter()
        .filter(|(m, _, _)| m == "DELETE")
        .collect();
    assert_eq!(gcp_deletes.len(), 1);
    assert!(gcp_deletes[0].1.ends_with("/instances/gcp-spot-1"));

    let az_deletes: Vec<_> = azure_transport
        .recorded()
        .into_iter()
        .filter(|r| r.method == "DELETE")
        .collect();
    assert_eq!(az_deletes.len(), 1);
    assert!(
        az_deletes[0]
            .url
            .contains("virtualMachineScaleSets/rvisor-burst-5-t2/virtualMachines/1")
    );
}

#[test]
fn bursting_policy_blocks_azure_spot_on_cost_ceiling_and_sensitive_workloads() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_730_000_000_000));

    // Tier 1: Primary AWS spot at 20 cents/hr, out of capacity.
    let aws = SimulatedCloudDriver::new(
        "us-east-1",
        aws_catalog(),
        generous_quota(),
        Arc::clone(&clock),
    );
    aws.set_capacity_cap("c7g.2xlarge", CapacityType::Spot, 0);

    // Tier 2: Azure Spot at 80 cents/hr (4.0x baseline > 2.5x ceiling) and allow_sensitive = false.
    let azure_transport = MockAzureTransport::new(vec![]);
    let azure = AzureSpotDriver::with_transport(
        default_azure_config(AzureAuthConfig::static_bearer("az-tok")),
        Arc::clone(&clock),
        azure_transport.clone(),
    );

    let policy = BurstingPolicy {
        max_cost_multiplier_bps: 25_000, // 2.5x max
        baseline_cost_cents_per_hr: Some(20),
        allow_sensitive_bursting: false,
        failure_cooldown_ms: 60_000,
        partial_fill_spillover: true,
    };

    let router = BurstingCloudRouter::new(
        "global-east",
        vec![
            BurstTierConfig {
                name: "aws-spot".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 20,
                priority: 1,
                driver: Box::new(aws),
            },
            BurstTierConfig {
                name: "azure-spot".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 80,
                priority: 2,
                driver: Box::new(azure),
            },
        ],
        policy,
        Arc::clone(&clock),
    );

    let req = FleetLaunchRequest {
        target_count: 2,
        candidate_machine_types: vec!["c7g.2xlarge".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "global-east".to_owned(),
        idempotency_token: "cost-blocked".to_owned(),
    };

    // 1. Non-sensitive request: AWS has 0 capacity, Azure Spot is skipped due to cost ceiling (80 > 50).
    let cost_err = router
        .launch_fleet(&req)
        .expect_err("Azure Spot over cost ceiling must be blocked");
    assert!(matches!(cost_err, CloudError::InsufficientCapacity(_)));
    assert_eq!(
        router
            .stats()
            .tier_by_name("azure-spot")
            .unwrap()
            .cost_skips,
        1
    );
    assert!(
        azure_transport.recorded().is_empty(),
        "Azure transport must never be called when skipped by cost ceiling"
    );

    // 2. Sensitive request with allow_sensitive_bursting = false: Azure Spot is skipped by sensitivity gate.
    // Even if we also test with a cheaper Azure tier, sensitive workloads must never reach Azure Spot.
    let azure_cheap_transport = MockAzureTransport::new(vec![]);
    let azure_cheap = AzureSpotDriver::with_transport(
        default_azure_config(AzureAuthConfig::static_bearer("az-tok")),
        Arc::clone(&clock),
        azure_cheap_transport.clone(),
    );
    let aws_sensitive_empty = SimulatedCloudDriver::new(
        "us-east-1",
        aws_catalog(),
        generous_quota(),
        Arc::clone(&clock),
    );
    aws_sensitive_empty.set_capacity_cap("c7g.2xlarge", CapacityType::OnDemand, 0);

    let sensitive_router = BurstingCloudRouter::new(
        "global-east",
        vec![
            BurstTierConfig {
                name: "dedicated-primary".to_owned(),
                kind: BurstTierKind::PrimaryCloudOnDemand,
                allow_sensitive: true,
                unit_cost_cents_per_hr: 50,
                priority: 1,
                driver: Box::new(aws_sensitive_empty),
            },
            BurstTierConfig {
                name: "azure-spot".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 30,
                priority: 2,
                driver: Box::new(azure_cheap),
            },
        ],
        BurstingPolicy {
            allow_sensitive_bursting: false,
            ..BurstingPolicy::default()
        },
        clock,
    );

    let sens_err = sensitive_router
        .launch_fleet_with_sensitivity(&req, true)
        .expect_err("sensitive launch must not spill over to Azure Spot");
    assert!(
        matches!(sens_err, CloudError::InsufficientCapacity(ref m) if m.contains("sensitive")),
        "expected sensitive spillover block, got {sens_err:?}"
    );
    assert_eq!(
        sensitive_router
            .stats()
            .tier_by_name("azure-spot")
            .unwrap()
            .sensitive_skips,
        1
    );
    assert!(
        azure_cheap_transport.recorded().is_empty(),
        "Azure Spot transport must never be called for sensitive workloads"
    );
}
