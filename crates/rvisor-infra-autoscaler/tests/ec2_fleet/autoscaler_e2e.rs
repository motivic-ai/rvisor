use rvisor_infra_autoscaler::ec2_fleet::{AwsEc2FleetDriver, Ec2FleetConfig};
use rvisor_infra_autoscaler::fleet_cloud::ManualClock;
use rvisor_infra_autoscaler::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, DemandBucket, FleetDemandSnapshot, LeaseToken,
};
use rvisor_infra_autoscaler::state_machine::WorkerLifecycleState;
use rvisor_protocol::{HostArch, JobTier};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::harness::{MockEc2Server, MockHttpReply, generous_quota, sample_catalog, test_creds};

#[test]
fn autoscaler_core_end_to_end_with_aws_ec2_fleet_driver() {
    #[derive(Clone)]
    struct MockInst {
        id: String,
        machine_type: String,
        lifecycle: String,
        state: String,
        az: String,
        worker_id: Option<String>,
    }

    let state: Arc<Mutex<(u64, BTreeMap<String, MockInst>)>> = Arc::new(Mutex::new({
        let mut map = BTreeMap::new();
        map.insert(
            "i-0existing00000001".to_owned(),
            MockInst {
                id: "i-0existing00000001".to_owned(),
                machine_type: "c7g.4xlarge".to_owned(),
                lifecycle: "on-demand".to_owned(),
                state: "running".to_owned(),
                az: "us-west-2a".to_owned(),
                worker_id: Some("worker-existing-1".to_owned()),
            },
        );
        (1, map)
    }));

    let state_bg = Arc::clone(&state);
    let server = MockEc2Server::start(Arc::new(move |req| {
        let action = req.params.get("Action").map(String::as_str).unwrap_or("");
        let mut guard = state_bg.lock().unwrap_or_else(|p| p.into_inner());
        match action {
            "DescribeInstances" => {
                let mut items_xml = String::new();
                for inst in guard.1.values() {
                    if inst.state == "terminated" {
                        continue;
                    }
                    let lifecycle_tag = if inst.lifecycle == "spot" {
                        "<instanceLifecycle>spot</instanceLifecycle>"
                    } else {
                        ""
                    };
                    let worker_tag = match &inst.worker_id {
                        Some(w) => {
                            format!("<item><key>rvisor:worker_id</key><value>{w}</value></item>")
                        }
                        None => String::new(),
                    };
                    items_xml.push_str(&format!(
                        "<item>\
                           <instanceId>{}</instanceId>\
                           <instanceType>{}</instanceType>\
                           {lifecycle_tag}\
                           <instanceState><name>{}</name></instanceState>\
                           <placement><availabilityZone>{}</availabilityZone></placement>\
                           <launchTime>2026-01-15T12:00:00Z</launchTime>\
                           <tagSet>\
                             <item><key>rvisor:cluster</key><value>rvisor-e2e</value></item>\
                             {worker_tag}\
                           </tagSet>\
                         </item>",
                        inst.id, inst.machine_type, inst.state, inst.az
                    ));
                }
                MockHttpReply::ok_xml(format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <reservationSet>
    <item><instancesSet>{items_xml}</instancesSet></item>
  </reservationSet>
</DescribeInstancesResponse>"#
                ))
            }
            "CreateFleet" => {
                let count: u32 = req
                    .params
                    .get("TargetCapacitySpecification.TotalTargetCapacity")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1);
                let lifecycle = req
                    .params
                    .get("TargetCapacitySpecification.DefaultTargetCapacityType")
                    .cloned()
                    .unwrap_or_else(|| "on-demand".to_owned());
                let machine_type = req
                    .params
                    .get("LaunchTemplateConfigs.1.Overrides.1.InstanceType")
                    .cloned()
                    .unwrap_or_else(|| "c7g.4xlarge".to_owned());

                let mut id_items = String::new();
                for _ in 0..count {
                    guard.0 += 1;
                    let id = format!("i-0e2e{:013}", guard.0);
                    id_items.push_str(&format!("<item>{id}</item>"));
                    guard.1.insert(
                        id.clone(),
                        MockInst {
                            id,
                            machine_type: machine_type.clone(),
                            lifecycle: lifecycle.clone(),
                            state: "pending".to_owned(),
                            az: "us-west-2a".to_owned(),
                            worker_id: None,
                        },
                    );
                }
                MockHttpReply::ok_xml(format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <fleetId>fleet-e2e</fleetId>
  <fleetInstanceSet>
    <item>
      <availabilityZone>us-west-2a</availabilityZone>
      <instanceType>{machine_type}</instanceType>
      <lifecycle>{lifecycle}</lifecycle>
      <instanceIds>{id_items}</instanceIds>
      <launchTemplateAndOverrides>
        <overrides>
          <instanceType>{machine_type}</instanceType>
        </overrides>
      </launchTemplateAndOverrides>
    </item>
  </fleetInstanceSet>
  <errorSet/>
</CreateFleetResponse>"#
                ))
            }
            "TerminateInstances" => {
                let mut items = String::new();
                let mut idx = 1usize;
                while let Some(id) = req.params.get(&format!("InstanceId.{idx}")) {
                    if let Some(inst) = guard.1.get_mut(id) {
                        inst.state = "terminated".to_owned();
                    }
                    items.push_str(&format!(
                        "<item><instanceId>{id}</instanceId><currentState><name>shutting-down</name></currentState></item>"
                    ));
                    idx += 1;
                }
                MockHttpReply::ok_xml(format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<TerminateInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <instancesSet>{items}</instancesSet>
</TerminateInstancesResponse>"#
                ))
            }
            other => MockHttpReply::err_xml("400 Bad Request", format!("unknown action {other}")),
        }
    }));

    let clock = Arc::new(ManualClock::new(1_768_480_500_000));
    let mut cfg = Ec2FleetConfig::new(
        "us-west-2",
        "rvisor-e2e",
        "lt-0e2e0000000000001",
        sample_catalog(),
        generous_quota(),
    );
    cfg.endpoint_url = Some(server.endpoint_url());

    let driver = AwsEc2FleetDriver::new(
        cfg,
        test_creds(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::fleet_cloud::Clock>,
    );

    let core_cfg = AutoscalerCoreConfig {
        headroom_bps: 0,
        idle_scale_down_cooldown_ms: 10_000,
        idle_drain_timeout_ms: 5_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 0,
        allow_spot_to_on_demand_fallback: false,
    };
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), core_cfg);

    let lease = LeaseToken {
        owner_id: "autoscaler-1".to_owned(),
        region: "us-west-2".to_owned(),
        fencing_token: 1,
        expires_at_unix_ms: 1_768_480_999_000,
    };

    // 1. Startup reconciliation adopts the pre-existing EC2 instance via DescribeInstances.
    let reconcile = core
        .reconcile_startup(&lease)
        .expect("reconcile_startup via EC2 DescribeInstances");
    assert_eq!(reconcile.adopted_instances, vec!["i-0existing00000001"]);
    assert_eq!(
        core.worker("i-0existing00000001")
            .unwrap()
            .worker_id
            .as_deref(),
        Some("worker-existing-1")
    );
    // Move adopted worker to Active with active workload so it isn't scaled down yet.
    core.transition_worker("i-0existing00000001", WorkerLifecycleState::Active)
        .unwrap();
    core.update_worker_load("i-0existing00000001", 2, 16_000, 32_768, 100_000, 0)
        .unwrap();

    // 2. Scale-up via EC2 CreateFleet for additional OnDemand CPU demand.
    let demand_up = FleetDemandSnapshot {
        passive: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            2,
            16_000,
            32_768,
            100_000,
        )],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            1,
            16_000,
            32_768,
            50_000,
        )],
    };
    let up_report = core.step(&lease, &demand_up).expect("scale-up step");
    assert_eq!(up_report.launched.len(), 1);
    let launched_id = up_report.launched[0].instance_id.clone();
    assert!(launched_id.starts_with("i-0e2e"));

    // Transition the newly launched worker through Attesting -> Joining -> Active (idle).
    core.transition_worker(&launched_id, WorkerLifecycleState::Attesting)
        .unwrap();
    core.transition_worker(&launched_id, WorkerLifecycleState::Joining)
        .unwrap();
    core.transition_worker(&launched_id, WorkerLifecycleState::Active)
        .unwrap();
    core.update_worker_load("i-0existing00000001", 0, 0, 0, 0, 0)
        .unwrap();

    // 3. Advance clock past idle cooldown; zero demand triggers drain -> terminate via EC2 TerminateInstances.
    clock.advance_ms(15_000);
    let zero_demand = FleetDemandSnapshot::default();
    let drain_report = core
        .step(&lease, &zero_demand)
        .expect("scale-down drain step");
    assert_eq!(drain_report.drains_started.len(), 2);

    // Next tick drains 0-job workers and calls EC2 TerminateInstances.
    clock.advance_ms(1_000);
    let term_report = core
        .step(&lease, &zero_demand)
        .expect("scale-down terminate step");
    assert_eq!(term_report.terminations_requested.len(), 2);

    // Next tick confirms Terminated via EC2 DescribeInstances.
    clock.advance_ms(1_000);
    let confirm_report = core
        .step(&lease, &zero_demand)
        .expect("termination confirmation step");
    assert_eq!(confirm_report.terminations_confirmed.len(), 2);
    assert_eq!(
        core.worker(&launched_id).unwrap().lifecycle,
        WorkerLifecycleState::Terminated
    );
    assert_eq!(
        core.worker("i-0existing00000001").unwrap().lifecycle,
        WorkerLifecycleState::Terminated
    );
}
