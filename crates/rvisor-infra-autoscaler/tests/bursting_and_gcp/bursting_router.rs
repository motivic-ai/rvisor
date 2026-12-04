use rvisor_infra_autoscaler::bursting::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    BareMetalHostSlot, BareMetalReservationDriver, CapacityType, CloudDriver, CloudError,
    CloudInstance, FleetLaunchRequest, ManualClock, ProviderInstanceState, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::gcp_spot::{
    GcpCredentials, GcpHttpResponse, GcpHttpTransport, GcpSpotConfig, GcpSpotDriver,
    build_delete_instance_path,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::harness::{
    MockGceServer, MockReply, aws_catalog, bm_catalog, gcp_catalog, generous_quota,
};

#[test]
fn bursting_router_partial_fill_spillover_across_bare_metal_aws_and_gcp() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    // Tier 0: BareMetal with 2 slots
    let bm = BareMetalReservationDriver::new(
        "us-east-1",
        bm_catalog(),
        vec![
            BareMetalHostSlot {
                host_id: "bm-01".to_owned(),
                machine_type: "bm.arm64.8c".to_owned(),
                availability_zone: "rack-a".to_owned(),
                ssh_endpoint: "10.0.1.1:22".to_owned(),
                labels: BTreeMap::new(),
            },
            BareMetalHostSlot {
                host_id: "bm-02".to_owned(),
                machine_type: "bm.arm64.8c".to_owned(),
                availability_zone: "rack-a".to_owned(),
                ssh_endpoint: "10.0.1.2:22".to_owned(),
                labels: BTreeMap::new(),
            },
        ],
        clock.clone(),
    );

    // Tier 1: Primary Cloud Spot (Simulated AWS) capped at 2 instances
    let aws_sim =
        SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());
    aws_sim.set_capacity_cap("c7g.2xlarge", CapacityType::Spot, 2);

    // Tier 2: Burst Cloud Spot (GcpSpotDriver backed by loopback mock GCE server)
    let gcp_server = MockGceServer::start(vec![MockReply::json(
        "200 OK",
        r#"{
            "name": "op-gcp-burst-1",
            "status": "DONE",
            "instances": [
                {
                    "name": "gcp-burst-001",
                    "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                    "zone": "zones/us-central1-a",
                    "status": "RUNNING",
                    "scheduling": {"provisioningModel": "SPOT"}
                }
            ]
        }"#,
    )]);
    let mut gcp_cfg = GcpSpotConfig::new(
        "rvisor-burst",
        "us-central1-a",
        "prod",
        gcp_catalog(),
        generous_quota(),
    );
    gcp_cfg.endpoint_url = Some(gcp_server.base_url());
    let gcp_driver = GcpSpotDriver::new(
        gcp_cfg,
        GcpCredentials::new("rvisor-burst", "us-central1-a", "ya29.burst"),
        clock.clone(),
    );

    let router = BurstingCloudRouter::new(
        "global",
        vec![
            BurstTierConfig {
                name: "gcp-spot".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 180,
                priority: 20,
                driver: Box::new(gcp_driver),
            },
            BurstTierConfig {
                name: "bare-metal".to_owned(),
                kind: BurstTierKind::BareMetal,
                allow_sensitive: true,
                unit_cost_cents_per_hr: 100,
                priority: 0,
                driver: Box::new(bm),
            },
            BurstTierConfig {
                name: "aws-spot".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 140,
                priority: 10,
                driver: Box::new(aws_sim),
            },
        ],
        BurstingPolicy::default(),
        clock.clone(),
    );

    // Priority sorting check: bare-metal (0), aws-spot (10), gcp-spot (20)
    assert_eq!(
        router.tier_names(),
        vec!["bare-metal", "aws-spot", "gcp-spot"]
    );

    // Request 5 instances -> 2 from bare-metal + 2 from aws-spot + 1 from gcp-spot!
    let res = router
        .launch_fleet(&FleetLaunchRequest {
            target_count: 5,
            candidate_machine_types: vec!["bm.arm64.8c".to_owned()],
            capacity_type: CapacityType::OnDemand,
            region: "global".to_owned(),
            idempotency_token: "burst-5".to_owned(),
        })
        .expect("5 instances fulfilled across 3 tiers");

    assert_eq!(res.launched.len(), 5);
    assert_eq!(res.launched[0].instance_id, "bm-01");
    assert_eq!(res.launched[1].instance_id, "bm-02");
    assert!(res.launched[2].instance_id.starts_with("sim-us-east-1-"));
    assert!(res.launched[3].instance_id.starts_with("sim-us-east-1-"));
    assert_eq!(res.launched[4].instance_id, "gcp-burst-001");

    let stats = router.stats();
    assert_eq!(stats.tier_by_name("bare-metal").unwrap().launched, 2);
    assert_eq!(
        stats.tier_by_name("bare-metal").unwrap().capacity_fallbacks,
        1
    );
    assert_eq!(stats.tier_by_name("aws-spot").unwrap().launched, 2);
    assert_eq!(
        stats.tier_by_name("aws-spot").unwrap().capacity_fallbacks,
        1
    );
    assert_eq!(stats.tier_by_name("gcp-spot").unwrap().launched, 1);
    assert_eq!(stats.total_launched(), 5);

    // Queue list & delete replies for GCP server to verify describe_instances and targeted terminate.
    gcp_server.push_reply(MockReply::json(
        "200 OK",
        r#"{
            "items": [{
                "name": "gcp-burst-001",
                "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                "zone": "zones/us-central1-a",
                "status": "RUNNING",
                "scheduling": {"provisioningModel": "SPOT"}
            }]
        }"#,
    ));
    gcp_server.push_reply(MockReply::json("200 OK", r#"{"status":"DONE"}"#));

    // describe_instances aggregates all 5 live instances across all 3 tiers.
    let all = router.describe_instances().expect("describe aggregates");
    assert_eq!(all.len(), 5);

    // terminate_instances routes each ID to its exact owning tier!
    let aws_id = res.launched[2].instance_id.clone();
    let terminated = router
        .terminate_instances(&[
            "bm-01".to_owned(),
            aws_id.clone(),
            "gcp-burst-001".to_owned(),
        ])
        .expect("targeted terminate succeeds");
    assert_eq!(terminated.len(), 3);
    assert!(terminated.contains(&"bm-01".to_owned()));
    assert!(terminated.contains(&aws_id));
    assert!(terminated.contains(&"gcp-burst-001".to_owned()));

    // Verify GCP server received DELETE ONLY for gcp-burst-001 (not bm-01 or aws_id).
    let gcp_reqs = gcp_server.recorded();
    let deletes: Vec<&str> = gcp_reqs
        .iter()
        .filter(|r| r.method == "DELETE")
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(
        deletes,
        vec![build_delete_instance_path(
            "rvisor-burst",
            "us-central1-a",
            "gcp-burst-001"
        )]
    );
}

struct FailingMockTransport {
    should_fail: Arc<AtomicBool>,
}

impl GcpHttpTransport for FailingMockTransport {
    fn send_json(
        &self,
        method: &str,
        _path: &str,
        _auth_bearer: &str,
        _body: Option<&str>,
    ) -> Result<GcpHttpResponse, CloudError> {
        if method == "POST" && self.should_fail.load(Ordering::SeqCst) {
            return Ok(GcpHttpResponse {
                status_code: 404,
                body: r#"{"error":{"errors":[{"reason":"ZONE_RESOURCE_POOL_EXHAUSTED","message":"empty"}]}}"#.to_owned(),
            });
        }
        Ok(GcpHttpResponse {
            status_code: 200,
            body: r#"{
                "instances": [{
                    "name": "gcp-recovered-01",
                    "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
                    "zone": "zones/us-central1-a",
                    "status": "RUNNING",
                    "scheduling": {"provisioningModel": "SPOT"}
                }]
            }"#
            .to_owned(),
        })
    }
}

#[test]
fn bursting_router_cooldown_skips_failed_tier_until_manual_clock_advances() {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let fail_primary = Arc::new(AtomicBool::new(true));

    let primary_cfg = GcpSpotConfig::new(
        "proj",
        "us-central1-a",
        "prod",
        gcp_catalog(),
        generous_quota(),
    );
    let primary_gcp = GcpSpotDriver::with_transport(
        primary_cfg,
        GcpCredentials::new("proj", "us-central1-a", "tok"),
        clock.clone(),
        FailingMockTransport {
            should_fail: Arc::clone(&fail_primary),
        },
    );

    let secondary =
        SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());

    let router = BurstingCloudRouter::new(
        "global",
        vec![
            BurstTierConfig {
                name: "primary-gcp".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 100,
                priority: 0,
                driver: Box::new(primary_gcp),
            },
            BurstTierConfig {
                name: "secondary-aws".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 120,
                priority: 1,
                driver: Box::new(secondary),
            },
        ],
        BurstingPolicy {
            failure_cooldown_ms: 30_000,
            ..BurstingPolicy::default()
        },
        clock.clone(),
    );

    let req = FleetLaunchRequest {
        target_count: 1,
        candidate_machine_types: vec!["n2-standard-8".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "global".to_owned(),
        idempotency_token: String::new(),
    };

    // Call 1: primary fails with InsufficientCapacity -> enters cooldown, secondary fulfills.
    let r1 = router.launch_fleet(&req).expect("fallback succeeds");
    assert!(r1.launched[0].instance_id.starts_with("sim-us-east-1-"));
    assert!(router.tier_in_cooldown(0));
    assert!(!router.tier_in_cooldown(1));
    assert_eq!(router.stats().tier(0).unwrap().attempts, 1);
    assert_eq!(router.stats().tier(0).unwrap().capacity_fallbacks, 1);

    // Even if primary heals now, it is still in cooldown for 30s.
    fail_primary.store(false, Ordering::SeqCst);
    clock.advance_ms(15_000);
    assert!(router.tier_in_cooldown(0));

    // Call 2: primary is skipped due to cooldown (attempts stays 1, cooldown_skips becomes 1).
    let r2 = router
        .launch_fleet(&req)
        .expect("secondary fulfills during cooldown");
    assert!(r2.launched[0].instance_id.starts_with("sim-us-east-1-"));
    assert_eq!(router.stats().tier(0).unwrap().attempts, 1);
    assert_eq!(router.stats().tier(0).unwrap().cooldown_skips, 1);

    // Advance clock past failure_cooldown_ms (total +30_000ms) -> primary recovers!
    clock.advance_ms(15_000);
    assert!(!router.tier_in_cooldown(0));

    let r3 = router
        .launch_fleet(&req)
        .expect("primary recovers after cooldown");
    assert_eq!(r3.launched[0].instance_id, "gcp-recovered-01");
    assert_eq!(router.stats().tier(0).unwrap().attempts, 2);
    assert_eq!(router.stats().tier(0).unwrap().launched, 1);
}

#[test]
fn bursting_router_sensitive_isolation_and_cost_ceiling() {
    let clock = Arc::new(ManualClock::new(2_000_000));

    // Empty bare-metal tier (0 free slots) + non-sensitive cloud tier
    let bm = BareMetalReservationDriver::new("us-east-1", bm_catalog(), Vec::new(), clock.clone());
    let cloud =
        SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());

    let router = BurstingCloudRouter::new(
        "global",
        vec![
            BurstTierConfig {
                name: "bare-metal".to_owned(),
                kind: BurstTierKind::BareMetal,
                allow_sensitive: true,
                unit_cost_cents_per_hr: 100,
                priority: 0,
                driver: Box::new(bm),
            },
            BurstTierConfig {
                name: "public-cloud-spot".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 150,
                priority: 1,
                driver: Box::new(cloud),
            },
        ],
        BurstingPolicy {
            allow_sensitive_bursting: false,
            ..BurstingPolicy::default()
        },
        clock.clone(),
    );

    let req = FleetLaunchRequest {
        target_count: 1,
        candidate_machine_types: vec!["bm.arm64.8c".to_owned()],
        capacity_type: CapacityType::OnDemand,
        region: "global".to_owned(),
        idempotency_token: String::new(),
    };

    // sensitive = true MUST NOT spill onto public-cloud-spot!
    let err = router
        .launch_fleet_with_sensitivity(&req, true)
        .unwrap_err();
    assert!(
        matches!(err, CloudError::InsufficientCapacity(_)),
        "expected InsufficientCapacity, got {err:?}"
    );
    let stats = router.stats();
    assert_eq!(stats.tier_by_name("public-cloud-spot").unwrap().attempts, 0);
    assert_eq!(
        stats
            .tier_by_name("public-cloud-spot")
            .unwrap()
            .sensitive_skips,
        1
    );

    // Now test cost ceiling: baseline = 100 cents/hr, max_cost_multiplier_bps = 20_000 (2.0x = 200 cents/hr).
    // Tier 0 (100 cents/hr) is out of capacity; Tier 1 (350 cents/hr > 200) must be blocked!
    let primary_empty =
        SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());
    primary_empty.set_capacity_cap("c7g.2xlarge", CapacityType::Spot, 0);
    let expensive_od =
        SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());

    let cost_router = BurstingCloudRouter::new(
        "global",
        vec![
            BurstTierConfig {
                name: "cheap-spot".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 100,
                priority: 0,
                driver: Box::new(primary_empty),
            },
            BurstTierConfig {
                name: "expensive-ondemand".to_owned(),
                kind: BurstTierKind::BurstCloudOnDemand,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 350,
                priority: 1,
                driver: Box::new(expensive_od),
            },
        ],
        BurstingPolicy {
            max_cost_multiplier_bps: 20_000, // 2.0x ceiling => max 200 cents/hr
            ..BurstingPolicy::default()
        },
        clock,
    );

    let cost_err = cost_router
        .launch_fleet(&FleetLaunchRequest {
            target_count: 1,
            candidate_machine_types: vec!["c7g.2xlarge".to_owned()],
            capacity_type: CapacityType::Spot,
            region: "global".to_owned(),
            idempotency_token: String::new(),
        })
        .unwrap_err();
    assert!(matches!(cost_err, CloudError::InsufficientCapacity(_)));
    let cstats = cost_router.stats();
    assert_eq!(
        cstats.tier_by_name("expensive-ondemand").unwrap().attempts,
        0
    );
    assert_eq!(
        cstats
            .tier_by_name("expensive-ondemand")
            .unwrap()
            .cost_skips,
        1
    );
}

#[test]
fn bursting_router_terminate_broadcasts_for_adopted_unknown_instance() {
    let clock = Arc::new(ManualClock::new(3_000_000));
    let t0 = SimulatedCloudDriver::new("us-east-1", aws_catalog(), generous_quota(), clock.clone());
    let t1 = SimulatedCloudDriver::new("us-west-2", aws_catalog(), generous_quota(), clock.clone());

    // Pre-existing adopted instance on t1 that the router never launched.
    t1.insert_instance(CloudInstance {
        instance_id: "adopted-west-99".to_owned(),
        machine_type: "c7g.2xlarge".to_owned(),
        capacity_type: CapacityType::Spot,
        region: "us-west-2".to_owned(),
        availability_zone: "us-west-2a".to_owned(),
        provider_state: ProviderInstanceState::Running,
        launched_at_unix_ms: 2_900_000,
        worker_id: None,
        labels: BTreeMap::new(),
    });

    let router = BurstingCloudRouter::new(
        "global",
        vec![
            BurstTierConfig {
                name: "east".to_owned(),
                kind: BurstTierKind::PrimaryCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 100,
                priority: 0,
                driver: Box::new(t0),
            },
            BurstTierConfig {
                name: "west".to_owned(),
                kind: BurstTierKind::BurstCloudSpot,
                allow_sensitive: false,
                unit_cost_cents_per_hr: 100,
                priority: 1,
                driver: Box::new(t1),
            },
        ],
        BurstingPolicy::default(),
        clock,
    );

    let terminated = router
        .terminate_instances(&["adopted-west-99".to_owned()])
        .expect("broadcast terminate finds adopted instance");
    assert_eq!(terminated, vec!["adopted-west-99".to_owned()]);
}
