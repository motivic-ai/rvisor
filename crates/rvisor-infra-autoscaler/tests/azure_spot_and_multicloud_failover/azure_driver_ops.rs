use rvisor_infra_autoscaler::azure_spot::{
    AzureAuthConfig, AzureEvictionPolicy, AzureSpotDriver, DEFAULT_AZURE_API_VERSION,
    build_vmss_create_body,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, Clock, CloudDriver, FleetLaunchRequest, ManualClock, ProviderInstanceState,
};
use rvisor_infra_autoscaler::json::parse_json;
use std::sync::Arc;

use crate::harness::{MockAzureTransport, default_azure_config, json_resp};

// ============================================================================
// AzureSpotDriver unit & offline integration tests
// ============================================================================

#[test]
fn azure_spot_and_on_demand_launch_payloads_and_response_parsing() {
    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let mut cfg = default_azure_config(AzureAuthConfig::static_bearer("secret-azure-token-123"));
    cfg.max_price_usd = Some(0.35);
    cfg.eviction_policy = AzureEvictionPolicy::Deallocate;
    cfg.subnet_id = Some(
        "/subscriptions/00000000-1111-2222-3333-444444444444/resourceGroups/rvisor-rg/providers/Microsoft.Network/virtualNetworks/vnet/subnets/workers".to_owned(),
    );
    cfg.image_id = Some(
        "/subscriptions/00000000-1111-2222-3333-444444444444/resourceGroups/rvisor-rg/providers/Microsoft.Compute/galleries/rvisor/images/worker/versions/1.0.0".to_owned(),
    );

    // Ensure Debug redacts static bearer tokens.
    let debug_str = format!("{:?}", cfg.auth);
    assert!(!debug_str.contains("secret-azure-token-123"));
    assert!(debug_str.contains("[REDACTED]"));

    let spot_reply = json_resp(
        200,
        r#"{
            "name": "rvisor-tok-spot-1",
            "location": "eastus",
            "zones": ["1", "2"],
            "sku": { "name": "Standard_D8s_v5", "capacity": 2 },
            "instances": [
                {
                    "name": "rvisor-tok-spot-1/0",
                    "location": "eastus",
                    "zones": ["1"],
                    "sku": { "name": "Standard_D8s_v5" },
                    "properties": {
                        "priority": "Spot",
                        "provisioningState": "Creating",
                        "privateIpAddress": "10.20.0.10"
                    },
                    "tags": {
                        "rvisor-cluster": "prod-east",
                        "rvisor-pool": "sandbox-spot",
                        "rvisor-worker-id": "w-az-0"
                    }
                },
                {
                    "name": "rvisor-tok-spot-1/1",
                    "location": "eastus",
                    "zones": ["2"],
                    "sku": { "name": "Standard_D8s_v5" },
                    "properties": {
                        "priority": "Spot",
                        "provisioningState": "Succeeded",
                        "privateIpAddress": "10.20.0.11"
                    },
                    "tags": {
                        "rvisor-cluster": "prod-east",
                        "rvisor-pool": "sandbox-spot"
                    }
                }
            ]
        }"#,
    );

    let on_demand_reply = json_resp(
        201,
        r#"{
            "name": "rvisor-tok-od-1",
            "location": "eastus",
            "zones": ["1"],
            "sku": { "name": "Standard_D8s_v5", "capacity": 1 },
            "properties": {
                "provisioningState": "Succeeded",
                "virtualMachineProfile": { "priority": "Regular" }
            },
            "tags": { "rvisor-cluster": "prod-east" }
        }"#,
    );

    let transport = MockAzureTransport::new(vec![spot_reply, on_demand_reply]);
    let driver = AzureSpotDriver::with_transport(cfg, clock, transport.clone());
    assert_eq!(driver.provider(), "azure");
    assert_eq!(driver.region(), "eastus");

    // 1. Spot launch
    let spot_req = FleetLaunchRequest {
        target_count: 2,
        candidate_machine_types: vec!["Standard_D8s_v5".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "eastus".to_owned(),
        idempotency_token: "tok-spot-1".to_owned(),
    };
    let spot_res = driver.launch_fleet(&spot_req).expect("spot launch ok");
    assert_eq!(spot_res.launched.len(), 2);
    assert_eq!(spot_res.launched[0].instance_id, "rvisor-tok-spot-1/0");
    assert_eq!(spot_res.launched[0].machine_type, "Standard_D8s_v5");
    assert_eq!(spot_res.launched[0].capacity_type, CapacityType::Spot);
    assert_eq!(spot_res.launched[0].availability_zone, "eastus-1");
    assert_eq!(
        spot_res.launched[0].provider_state,
        ProviderInstanceState::Pending
    );
    assert_eq!(spot_res.launched[0].worker_id.as_deref(), Some("w-az-0"));
    assert_eq!(
        spot_res.launched[0]
            .labels
            .get("private_ip")
            .map(String::as_str),
        Some("10.20.0.10")
    );
    assert_eq!(spot_res.launched[1].availability_zone, "eastus-2");
    assert_eq!(
        spot_res.launched[1].provider_state,
        ProviderInstanceState::Running
    );

    // 2. OnDemand launch
    let od_req = FleetLaunchRequest {
        target_count: 1,
        candidate_machine_types: vec!["Standard_D8s_v5".to_owned()],
        capacity_type: CapacityType::OnDemand,
        region: "eastus".to_owned(),
        idempotency_token: "tok-od-1".to_owned(),
    };
    let od_res = driver.launch_fleet(&od_req).expect("on-demand launch ok");
    assert_eq!(od_res.launched.len(), 1);
    assert_eq!(od_res.launched[0].instance_id, "rvisor-tok-od-1/0");
    assert_eq!(od_res.launched[0].capacity_type, CapacityType::OnDemand);

    // Inspect recorded HTTP requests.
    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 2);

    // Verify Spot PUT payload.
    assert_eq!(recorded[0].method, "PUT");
    assert!(
        recorded[0]
            .url
            .contains("virtualMachineScaleSets/rvisor-tok-spot-1")
    );
    assert!(
        recorded[0]
            .url
            .contains(&format!("api-version={DEFAULT_AZURE_API_VERSION}"))
    );
    assert!(recorded[0].headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("authorization") && v == "Bearer secret-azure-token-123"
    }));
    assert!(
        recorded[0].headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("x-ms-client-request-id") && v == "tok-spot-1"
        })
    );
    let spot_body = parse_json(recorded[0].body.as_deref().unwrap()).expect("valid spot JSON");
    assert_eq!(spot_body.get_str("location"), Some("eastus"));
    assert_eq!(
        spot_body.get("sku").and_then(|s| s.get_str("name")),
        Some("Standard_D8s_v5")
    );
    assert_eq!(
        spot_body
            .get("sku")
            .and_then(|s| s.get("capacity"))
            .and_then(|v| v.as_u64()),
        Some(2)
    );
    let vmp = spot_body
        .get("properties")
        .and_then(|p| p.get("virtualMachineProfile"))
        .expect("virtualMachineProfile");
    assert_eq!(vmp.get_str("priority"), Some("Spot"));
    assert_eq!(vmp.get_str("evictionPolicy"), Some("Deallocate"));
    assert_eq!(
        vmp.get("billingProfile").and_then(|b| b.get("maxPrice")),
        Some(&rvisor_infra_autoscaler::json::JsonValue::Number(0.35))
    );
    assert!(vmp.get("storageProfile").is_some());
    assert!(vmp.get("networkProfile").is_some());
    let tags = spot_body.get("tags").expect("tags");
    assert_eq!(tags.get_str("rvisor-cluster"), Some("prod-east"));
    assert_eq!(tags.get_str("rvisor-pool"), Some("sandbox-spot"));
    assert_eq!(tags.get_str("rvisor-worker-class"), Some("cpu-8c"));
    assert_eq!(tags.get_str("rvisor-capacity"), Some("spot"));

    // Verify OnDemand PUT payload omits Spot-only billingProfile/evictionPolicy.
    let od_body = parse_json(recorded[1].body.as_deref().unwrap()).expect("valid od JSON");
    let od_vmp = od_body
        .get("properties")
        .and_then(|p| p.get("virtualMachineProfile"))
        .expect("virtualMachineProfile");
    assert_eq!(od_vmp.get_str("priority"), Some("Regular"));
    assert!(od_vmp.get("evictionPolicy").is_none());
    assert!(od_vmp.get("billingProfile").is_none());
    assert_eq!(
        od_body
            .get("tags")
            .and_then(|t| t.get_str("rvisor-capacity")),
        Some("on-demand")
    );
}

#[test]
fn azure_spot_default_max_price_is_minus_one() {
    let cfg = default_azure_config(AzureAuthConfig::static_bearer("tok"));
    let req = FleetLaunchRequest {
        target_count: 1,
        candidate_machine_types: vec!["Standard_D8s_v5".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "eastus".to_owned(),
        idempotency_token: "default-price".to_owned(),
    };
    let body = build_vmss_create_body(&cfg, &req, "Standard_D8s_v5");
    let doc = parse_json(&body).expect("valid json");
    let vmp = doc
        .get("properties")
        .and_then(|p| p.get("virtualMachineProfile"))
        .unwrap();
    assert_eq!(vmp.get_str("evictionPolicy"), Some("Delete"));
    assert_eq!(
        vmp.get("billingProfile").and_then(|b| b.get("maxPrice")),
        Some(&rvisor_infra_autoscaler::json::JsonValue::Number(-1.0))
    );
}

#[test]
fn azure_managed_identity_token_caching_and_clock_driven_refresh() {
    // Start at t = 1_700_000_000_000 ms (1_700_000_000 s).
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let mut cfg = default_azure_config(AzureAuthConfig::ManagedIdentity {
        imds_endpoint: "http://169.254.169.254".to_owned(),
        client_id: Some("mi-client-42".to_owned()),
        resource: "https://management.azure.com/".to_owned(),
    });
    cfg.token_safety_margin_ms = 60_000; // refresh 60s before expiry

    let transport = MockAzureTransport::new(vec![
        // 1st IMDS token: expires at 1_700_000_600s (10 minutes from start)
        json_resp(
            200,
            r#"{"access_token":"imds-tok-1","expires_on":"1700000600"}"#,
        ),
        // 1st ARM call (list_instances)
        json_resp(200, r#"{"value":[]}"#),
        // 2nd ARM call (list_instances, still within cache window -> NO IMDS call!)
        json_resp(200, r#"{"value":[]}"#),
        // 2nd IMDS token after clock advances past expires_on - 60s
        json_resp(
            200,
            r#"{"access_token":"imds-tok-2","expires_on":"1700004200"}"#,
        ),
        // 3rd ARM call (list_instances, uses refreshed token)
        json_resp(200, r#"{"value":[]}"#),
    ]);

    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let driver = AzureSpotDriver::with_transport(cfg, clock_dyn, transport.clone());

    // First call triggers IMDS + ARM.
    assert!(driver.list_instances().unwrap().is_empty());

    // Advance 500s (still 100s before expiry, > 60s safety margin): token is cached.
    clock.advance_ms(500_000);
    assert!(driver.list_instances().unwrap().is_empty());

    // Advance another 50s (now 550s elapsed -> 50s before expiry, inside 60s safety margin): must refresh!
    clock.advance_ms(50_000);
    assert!(driver.list_instances().unwrap().is_empty());

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 5, "expected 2 IMDS calls + 3 ARM calls");

    // Check IMDS request #1.
    assert_eq!(recorded[0].method, "GET");
    assert!(
        recorded[0]
            .url
            .starts_with("http://169.254.169.254/metadata/identity/oauth2/token?")
    );
    assert!(recorded[0].url.contains("client_id=mi-client-42"));
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("metadata") && v == "true")
    );

    // Check ARM calls #1 and #2 both used imds-tok-1.
    assert!(
        recorded[1]
            .headers
            .iter()
            .any(|(k, v)| { k.eq_ignore_ascii_case("authorization") && v == "Bearer imds-tok-1" })
    );
    assert!(
        recorded[2]
            .headers
            .iter()
            .any(|(k, v)| { k.eq_ignore_ascii_case("authorization") && v == "Bearer imds-tok-1" })
    );

    // Check IMDS request #2 and ARM call #3 used imds-tok-2.
    assert!(recorded[3].url.contains("/metadata/identity/oauth2/token"));
    assert!(
        recorded[4]
            .headers
            .iter()
            .any(|(k, v)| { k.eq_ignore_ascii_case("authorization") && v == "Bearer imds-tok-2" })
    );
}

#[test]
fn azure_list_instances_pagination_filtering_and_state_mapping() {
    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let cfg = default_azure_config(AzureAuthConfig::static_bearer("tok"));

    let page1 = json_resp(
        200,
        r#"{
            "value": [
                {
                    "name": "rvisor-vm-running",
                    "location": "eastus",
                    "zones": ["1"],
                    "properties": {
                        "priority": "Spot",
                        "provisioningState": "Succeeded",
                        "hardwareProfile": { "vmSize": "Standard_D8s_v5" },
                        "instanceView": {
                            "statuses": [
                                { "code": "ProvisioningState/succeeded" },
                                { "code": "PowerState/running" }
                            ]
                        },
                        "privateIpAddress": "10.30.0.5"
                    },
                    "tags": {
                        "rvisor-cluster": "prod-east",
                        "rvisor-worker-id": "w-1"
                    }
                },
                {
                    "name": "other-cluster-vm",
                    "location": "eastus",
                    "properties": {
                        "provisioningState": "Succeeded",
                        "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                    },
                    "tags": { "rvisor-cluster": "staging" }
                }
            ],
            "nextLink": "https://management.azure.com/subscriptions/0000/page2"
        }"#,
    );

    let page2 = json_resp(
        200,
        r#"{
            "value": [
                {
                    "name": "rvisor-vm-deallocating",
                    "location": "eastus",
                    "zones": ["2"],
                    "properties": {
                        "priority": "Spot",
                        "provisioningState": "Succeeded",
                        "powerState": "PowerState/deallocating",
                        "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                    },
                    "tags": { "rvisor-cluster": "prod-east" }
                },
                {
                    "name": "rvisor-vm-deallocated",
                    "location": "eastus",
                    "properties": {
                        "priority": "Regular",
                        "provisioningState": "Succeeded",
                        "powerState": "PowerState/deallocated",
                        "hardwareProfile": { "vmSize": "Standard_E8s_v5" }
                    },
                    "tags": { "rvisor-cluster": "prod-east" }
                },
                {
                    "name": "rvisor-vm-creating",
                    "location": "eastus",
                    "properties": {
                        "priority": "Spot",
                        "provisioningState": "Creating",
                        "hardwareProfile": { "vmSize": "Standard_D8s_v5" }
                    },
                    "tags": { "rvisor-cluster": "prod-east" }
                }
            ]
        }"#,
    );

    let transport = MockAzureTransport::new(vec![page1, page2]);
    let driver = AzureSpotDriver::with_transport(cfg, clock, transport.clone());

    let instances = driver.list_instances().expect("list_instances ok");
    assert_eq!(
        instances.len(),
        4,
        "other-cluster-vm should be filtered out by rvisor-cluster tag"
    );
    assert_eq!(instances[0].instance_id, "rvisor-vm-running");
    assert_eq!(instances[0].provider_state, ProviderInstanceState::Running);
    assert_eq!(instances[0].capacity_type, CapacityType::Spot);
    assert_eq!(instances[0].worker_id.as_deref(), Some("w-1"));
    assert_eq!(
        instances[0].labels.get("private_ip").map(String::as_str),
        Some("10.30.0.5")
    );

    assert_eq!(instances[1].instance_id, "rvisor-vm-deallocating");
    assert_eq!(instances[1].provider_state, ProviderInstanceState::Stopping);

    assert_eq!(instances[2].instance_id, "rvisor-vm-deallocated");
    assert_eq!(
        instances[2].provider_state,
        ProviderInstanceState::Terminated
    );
    assert_eq!(instances[2].capacity_type, CapacityType::OnDemand);

    assert_eq!(instances[3].instance_id, "rvisor-vm-creating");
    assert_eq!(instances[3].provider_state, ProviderInstanceState::Pending);

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[1].url,
        "https://management.azure.com/subscriptions/0000/page2"
    );
}

#[test]
fn azure_terminate_instances_handles_vmss_standalone_and_idempotent_404() {
    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let cfg = default_azure_config(AzureAuthConfig::static_bearer("tok"));
    let transport = MockAzureTransport::new(vec![
        json_resp(202, ""),
        json_resp(
            404,
            r#"{"error":{"code":"ResourceNotFound","message":"gone"}}"#,
        ),
        json_resp(200, ""),
    ]);

    let driver = AzureSpotDriver::with_transport(cfg, clock, transport.clone());
    let terminated = driver
        .terminate_instances(&[
            "rvisor-scale-1/0".to_owned(),
            "rvisor-scale-1/99".to_owned(),
            "standalone-vm-7".to_owned(),
        ])
        .expect("terminate with 404 should succeed idempotently");

    assert_eq!(
        terminated,
        vec!["rvisor-scale-1/0".to_owned(), "standalone-vm-7".to_owned()]
    );

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].method, "DELETE");
    assert!(
        recorded[0]
            .url
            .contains("virtualMachineScaleSets/rvisor-scale-1/virtualMachines/0")
    );
    assert!(
        recorded[1]
            .url
            .contains("virtualMachineScaleSets/rvisor-scale-1/virtualMachines/99")
    );
    assert!(recorded[2].url.contains("virtualMachines/standalone-vm-7"));
}
