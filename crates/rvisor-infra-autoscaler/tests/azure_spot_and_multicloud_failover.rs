#![forbid(unsafe_code)]

//! Integration tests for `AzureSpotDriver` and 3-cloud (AWS + GCP + Azure) `BurstingCloudRouter`
//! failover (`Part of #687`).

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_autoscaler::azure_spot::{
    AzureAuthConfig, AzureEvictionPolicy, AzureHttpRequest, AzureHttpResponse, AzureHttpTransport,
    AzureSpotConfig, AzureSpotDriver, DEFAULT_AZURE_API_VERSION, build_vmss_create_body,
    classify_azure_error,
};
use rvisor_infra_autoscaler::bursting::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, MachineCatalogEntry, ManualClock, ProviderInstanceState, QuotaLimit,
    SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::gcp_spot::{
    GcpCredentials, GcpHttpResponse, GcpHttpTransport, GcpSpotConfig, GcpSpotDriver,
};
use rvisor_infra_autoscaler::json::parse_json;
use rvisor_protocol::HostArch;

// ============================================================================
// Shared test helpers & offline mock transports
// ============================================================================

fn azure_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry {
            machine_type: "Standard_D8s_v5".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 8_000,
            ram_mib: 32_768,
            disk_mib: 102_400,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 112,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 360_000,
        },
        MachineCatalogEntry {
            machine_type: "Standard_E8s_v5".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 8_000,
            ram_mib: 65_536,
            disk_mib: 102_400,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 112,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 450_000,
        },
    ]
}

fn gcp_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry {
        machine_type: "n2-standard-8".to_owned(),
        arch: HostArch::X86_64,
        cpu_millis: 8_000,
        ram_mib: 32_768,
        disk_mib: 102_400,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 110,
        numa_nodes: 1,
        supports_spot: true,
        supports_on_demand: true,
        hourly_cost_micros: 340_000,
    }]
}

fn aws_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry {
        machine_type: "c7g.2xlarge".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 8_000,
        ram_mib: 16_384,
        disk_mib: 102_400,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 120,
        numa_nodes: 1,
        supports_spot: true,
        supports_on_demand: true,
        hourly_cost_micros: 290_000,
    }]
}

fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn default_azure_config(auth: AzureAuthConfig) -> AzureSpotConfig {
    let mut cfg = AzureSpotConfig::new(
        "00000000-1111-2222-3333-444444444444",
        "rvisor-rg",
        "eastus",
        "prod-east",
        auth,
        azure_catalog(),
        generous_quota(),
    );
    cfg.pool_tag = Some("sandbox-spot".to_owned());
    cfg.worker_class_tag = Some("cpu-8c".to_owned());
    cfg.availability_zones = vec!["1".to_owned(), "2".to_owned()];
    cfg
}

#[derive(Clone)]
struct MockAzureTransport {
    recorded: Arc<Mutex<Vec<AzureHttpRequest>>>,
    replies: Arc<Mutex<VecDeque<AzureHttpResponse>>>,
}

impl MockAzureTransport {
    fn new(replies: Vec<AzureHttpResponse>) -> Self {
        Self {
            recorded: Arc::new(Mutex::new(Vec::new())),
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        }
    }

    fn recorded(&self) -> Vec<AzureHttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl AzureHttpTransport for MockAzureTransport {
    fn send(&self, req: &AzureHttpRequest) -> Result<AzureHttpResponse, CloudError> {
        self.recorded.lock().unwrap().push(req.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CloudError::Internal("no queued mock Azure reply".to_owned()))
    }
}

fn json_resp(status: u16, body: impl Into<String>) -> AzureHttpResponse {
    AzureHttpResponse {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.into(),
    }
}

type RecordedGcpCall = (String, String, Option<String>);

#[derive(Clone)]
struct MockGcpTransport {
    recorded: Arc<Mutex<Vec<RecordedGcpCall>>>,
    replies: Arc<Mutex<VecDeque<GcpHttpResponse>>>,
}

impl MockGcpTransport {
    fn new(replies: Vec<GcpHttpResponse>) -> Self {
        Self {
            recorded: Arc::new(Mutex::new(Vec::new())),
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        }
    }

    fn recorded(&self) -> Vec<RecordedGcpCall> {
        self.recorded.lock().unwrap().clone()
    }
}

impl GcpHttpTransport for MockGcpTransport {
    fn send_json(
        &self,
        method: &str,
        path: &str,
        _auth_bearer: &str,
        body: Option<&str>,
    ) -> Result<GcpHttpResponse, CloudError> {
        self.recorded.lock().unwrap().push((
            method.to_owned(),
            path.to_owned(),
            body.map(str::to_owned),
        ));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CloudError::Internal("no queued mock GCP reply".to_owned()))
    }
}

/// Mock AWS driver that can fail launches with `InsufficientCapacity` while tracking pre-existing
/// or launched instances and recording `terminate_instances` calls.
struct MockAwsDriver {
    region: String,
    catalog: Vec<MachineCatalogEntry>,
    fail_launch: AtomicBool,
    instances: Mutex<Vec<CloudInstance>>,
    terminated: Arc<Mutex<Vec<String>>>,
}

impl MockAwsDriver {
    fn failing_capacity(region: &str, terminated: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            region: region.to_owned(),
            catalog: aws_catalog(),
            fail_launch: AtomicBool::new(true),
            instances: Mutex::new(Vec::new()),
            terminated,
        }
    }

    fn insert_instance(&self, inst: CloudInstance) {
        self.instances.lock().unwrap().push(inst);
    }
}

impl CloudDriver for MockAwsDriver {
    fn provider(&self) -> &str {
        "aws"
    }

    fn region(&self) -> &str {
        &self.region
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self.instances.lock().unwrap().clone())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        Ok(generous_quota())
    }

    fn launch_fleet(&self, _req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        if self.fail_launch.load(Ordering::SeqCst) {
            return Err(CloudError::InsufficientCapacity(
                "AWS EC2 InsufficientInstanceCapacity in us-east-1".to_owned(),
            ));
        }
        Ok(FleetLaunchResult::default())
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        self.terminated.lock().unwrap().extend(ids.iter().cloned());
        let mut guard = self.instances.lock().unwrap();
        let mut accepted = Vec::new();
        for id in ids {
            if let Some(pos) = guard.iter().position(|i| &i.instance_id == id) {
                guard.remove(pos);
                accepted.push(id.clone());
            }
        }
        Ok(accepted)
    }
}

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

#[test]
fn azure_query_quotas_parses_compute_usages() {
    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let cfg = default_azure_config(AzureAuthConfig::static_bearer("tok"));
    let usages_reply = json_resp(
        200,
        r#"{
            "value": [
                {
                    "unit": "Count",
                    "currentValue": 24,
                    "limit": 200,
                    "name": { "value": "cores", "localizedValue": "Total Regional vCPUs" }
                },
                {
                    "unit": "Count",
                    "currentValue": 16,
                    "limit": 128,
                    "name": { "value": "lowPriorityCores", "localizedValue": "Total Regional Low-priority vCPUs" }
                },
                {
                    "unit": "Count",
                    "currentValue": 5,
                    "limit": 50,
                    "name": { "value": "virtualMachines", "localizedValue": "Virtual Machines" }
                },
                {
                    "unit": "Count",
                    "currentValue": 8,
                    "limit": 64,
                    "name": { "value": "standardDSv5Family", "localizedValue": "Standard DSv5 Family vCPUs" }
                },
                {
                    "unit": "Count",
                    "currentValue": 0,
                    "limit": 32,
                    "name": { "value": "standardDSv5SpotFamily", "localizedValue": "Standard DSv5 Spot Family vCPUs" }
                }
            ]
        }"#,
    );

    let transport = MockAzureTransport::new(vec![usages_reply]);
    let driver = AzureSpotDriver::with_transport(cfg, clock, transport.clone());

    let quotas = driver.quotas().expect("quotas ok");
    assert_eq!(quotas.on_demand, QuotaLimit::new(176, 45));
    assert_eq!(quotas.spot, QuotaLimit::new(112, 45));
    assert_eq!(
        quotas.per_family_on_demand.get("standardDSv5Family"),
        Some(&QuotaLimit::new(56, 56))
    );
    assert_eq!(
        quotas.per_family_spot.get("standardDSv5SpotFamily"),
        Some(&QuotaLimit::new(32, 32))
    );

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "GET");
    assert!(
        recorded[0]
            .url
            .contains("/providers/Microsoft.Compute/locations/eastus/usages?")
    );
}

#[test]
fn azure_error_classification_covers_capacity_quota_ratelimit_and_auth() {
    for code in [
        "SkuNotAvailable",
        "AllocationFailed",
        "ZonalAllocationFailed",
        "OverconstrainedZonalAllocationRequest",
        "OverconstrainedAllocationRequest",
    ] {
        let resp = json_resp(
            409,
            format!(r#"{{"error":{{"code":"{code}","message":"no capacity in eastus"}}}}"#),
        );
        let err = classify_azure_error(&resp, CapacityType::Spot, 4);
        assert!(
            matches!(err, CloudError::InsufficientCapacity(ref m) if m.contains(code)),
            "expected InsufficientCapacity for {code}, got {err:?}"
        );
    }

    // QuotaExceeded
    let quota_resp = json_resp(
        409,
        r#"{"error":{"code":"QuotaExceeded","message":"vCPU quota exceeded"}}"#,
    );
    assert_eq!(
        classify_azure_error(&quota_resp, CapacityType::Spot, 4),
        CloudError::QuotaExceeded {
            capacity_type: CapacityType::Spot,
            requested: 4,
            available: 0,
        }
    );

    // OperationNotAllowed with quota message
    let op_quota_resp = json_resp(
        409,
        r#"{"error":{"code":"OperationNotAllowed","message":"Operation could not be completed as it results in exceeding approved LowPriorityCores quota."}}"#,
    );
    assert_eq!(
        classify_azure_error(&op_quota_resp, CapacityType::Spot, 2),
        CloudError::QuotaExceeded {
            capacity_type: CapacityType::Spot,
            requested: 2,
            available: 0,
        }
    );

    // HTTP 429 with Retry-After
    let rate_resp = AzureHttpResponse {
        status: 429,
        headers: vec![("retry-after".to_owned(), "12".to_owned())],
        body: r#"{"error":{"code":"TooManyRequests","message":"slow down"}}"#.to_owned(),
    };
    let rate_err = classify_azure_error(&rate_resp, CapacityType::Spot, 1);
    assert!(
        matches!(rate_err, CloudError::RateLimited(ref m) if m.contains("Retry-After: 12")),
        "expected RateLimited with Retry-After, got {rate_err:?}"
    );

    // HTTP 401 -> auth error
    let auth_resp = json_resp(
        401,
        r#"{"error":{"code":"ExpiredAuthenticationToken","message":"token expired"}}"#,
    );
    let auth_err = classify_azure_error(&auth_resp, CapacityType::Spot, 1);
    assert!(
        matches!(auth_err, CloudError::InvalidRequest(ref m) if m.contains("401") && m.contains("authentication")),
        "expected auth InvalidRequest for 401, got {auth_err:?}"
    );
}

#[test]
fn azure_driver_sku_fallback_when_first_candidate_is_unavailable() {
    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let cfg = default_azure_config(AzureAuthConfig::static_bearer("tok"));
    let transport = MockAzureTransport::new(vec![
        json_resp(
            409,
            r#"{"error":{"code":"SkuNotAvailable","message":"Standard_D8s_v5 unavailable"}}"#,
        ),
        json_resp(
            200,
            r#"{
                "name": "rvisor-fallback-c1",
                "location": "eastus",
                "sku": { "name": "Standard_E8s_v5", "capacity": 2 },
                "properties": {
                    "provisioningState": "Succeeded",
                    "virtualMachineProfile": { "priority": "Spot" }
                }
            }"#,
        ),
    ]);

    let driver = AzureSpotDriver::with_transport(cfg, clock, transport);
    let req = FleetLaunchRequest {
        target_count: 2,
        candidate_machine_types: vec!["Standard_D8s_v5".to_owned(), "Standard_E8s_v5".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "eastus".to_owned(),
        idempotency_token: "fallback".to_owned(),
    };

    let res = driver.launch_fleet(&req).expect("fallback SKU succeeded");
    assert_eq!(res.launched.len(), 2);
    assert_eq!(res.launched[0].machine_type, "Standard_E8s_v5");
    assert_eq!(res.insufficient_capacity.len(), 1);
    assert_eq!(res.insufficient_capacity[0].machine_type, "Standard_D8s_v5");
}

// ============================================================================
// Loopback StdHttpAzureTransport test (real TCP HTTP/1.1)
// ============================================================================

struct LoopbackHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    replies: Arc<Mutex<VecDeque<(&'static str, String)>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackHttpServer {
    fn start(replies: Vec<(&'static str, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let replies_q = Arc::new(Mutex::new(VecDeque::from(replies)));

        let stop_bg = Arc::clone(&stop);
        let rep_bg = Arc::clone(&replies_q);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        drain_http_request(&stream);
                        let (status_line, body) = rep_bg
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(("500 Internal Server Error", "{}".to_owned()));
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            replies: replies_q,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for LoopbackHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn drain_http_request(stream: &TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body);
    }
}

#[test]
fn std_http_azure_transport_executes_imds_and_arm_over_loopback_tcp() {
    let server = LoopbackHttpServer::start(vec![
        (
            "200 OK",
            r#"{"access_token":"loopback-tok","expires_on":"1800000000"}"#.to_owned(),
        ),
        (
            "200 OK",
            r#"{"value":[{"unit":"Count","currentValue":4,"limit":64,"name":{"value":"lowPriorityCores"}}]}"#.to_owned(),
        ),
    ]);

    let clock = Arc::new(ManualClock::new(1_730_000_000_000));
    let mut cfg = default_azure_config(AzureAuthConfig::ManagedIdentity {
        imds_endpoint: server.base_url(),
        client_id: None,
        resource: "https://management.azure.com/".to_owned(),
    });
    cfg.api_endpoint = server.base_url();

    let driver = AzureSpotDriver::new(cfg, clock);
    let quotas = driver.query_quotas().expect("loopback query_quotas ok");
    assert_eq!(quotas.spot.remaining_vcpus, 60);
    assert!(server.replies.lock().unwrap().is_empty());
}

// ============================================================================
// 3-Cloud BurstingCloudRouter failover (AWS -> GCP -> Azure)
// ============================================================================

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
