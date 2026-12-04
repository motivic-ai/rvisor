use rvisor_infra_autoscaler::ec2_fleet::{
    Ec2FleetConfig, build_create_fleet_params, parse_create_fleet_xml,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, FleetLaunchRequest, ProviderInstanceState,
};
use std::collections::BTreeMap;

use crate::harness::{generous_quota, sample_catalog};

#[test]
fn parse_create_fleet_xml_verbatim_live_aws_response() {
    // Verbatim AWS EC2 CreateFleetResponse observed during the live hardware smoke run (#1041).
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
    <requestId>06310fb2-6694-4671-bb79-abf1d4e5c509</requestId>
    <fleetId>fleet-d3261824-7317-699e-8e98-860a4cc94a0b</fleetId>
    <fleetInstanceSet>
        <item>
            <availabilityZone>us-east-1c</availabilityZone>
            <availabilityZoneId>use1-az4</availabilityZoneId>
            <instanceIds>
                <item>i-0f0d38d861eea6367</item>
            </instanceIds>
            <instanceType>t4g.nano</instanceType>
            <launchTemplateAndOverrides>
                <launchTemplateSpecification>
                    <launchTemplateId>lt-061f8179ac29380c1</launchTemplateId>
                    <version>1</version>
                </launchTemplateSpecification>
                <overrides>
                    <instanceType>t4g.nano</instanceType>
                    <subnetId>subnet-0277cb380e2ff120b</subnetId>
                </overrides>
            </launchTemplateAndOverrides>
            <lifecycle>spot</lifecycle>
            <subnetId>subnet-0277cb380e2ff120b</subnetId>
        </item>
    </fleetInstanceSet>
    <errorSet/>
</CreateFleetResponse>"#;

    let res = parse_create_fleet_xml(xml, "us-east-1", CapacityType::OnDemand, 1_768_480_496_000)
        .expect("parse live AWS CreateFleetResponse");
    assert_eq!(res.launched.len(), 1);
    assert!(res.insufficient_capacity.is_empty());

    let inst = &res.launched[0];
    assert_eq!(inst.instance_id, "i-0f0d38d861eea6367");
    assert_eq!(inst.machine_type, "t4g.nano");
    assert_eq!(inst.capacity_type, CapacityType::Spot);
    assert_eq!(inst.region, "us-east-1");
    assert_eq!(inst.availability_zone, "us-east-1c");
    assert_eq!(inst.provider_state, ProviderInstanceState::Pending);
    assert_eq!(inst.launched_at_unix_ms, 1_768_480_496_000);
}

#[test]
fn parse_create_fleet_xml_multi_item_fleet_instance_set_and_partial_error() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
    <requestId>req-multi-001</requestId>
    <fleetId>fleet-multi-001</fleetId>
    <fleetInstanceSet>
        <item>
            <availabilityZone>us-east-1a</availabilityZone>
            <instanceIds>
                <item>i-01111111111111111</item>
                <item>i-02222222222222222</item>
            </instanceIds>
            <instanceType>c7g.4xlarge</instanceType>
            <launchTemplateAndOverrides>
                <overrides>
                    <instanceType>c7g.4xlarge</instanceType>
                    <subnetId>subnet-111</subnetId>
                </overrides>
            </launchTemplateAndOverrides>
            <lifecycle>spot</lifecycle>
            <subnetId>subnet-111</subnetId>
        </item>
        <item>
            <availabilityZone>us-east-1b</availabilityZone>
            <instanceIds>
                <item>i-03333333333333333</item>
            </instanceIds>
            <instanceType>m7g.4xlarge</instanceType>
            <launchTemplateAndOverrides>
                <overrides>
                    <instanceType>m7g.4xlarge</instanceType>
                    <subnetId>subnet-222</subnetId>
                </overrides>
            </launchTemplateAndOverrides>
            <lifecycle>on-demand</lifecycle>
            <subnetId>subnet-222</subnetId>
        </item>
    </fleetInstanceSet>
    <errorSet>
        <item>
            <errorCode>InsufficientInstanceCapacity</errorCode>
            <errorMessage>Insufficient capacity for c7g.4xlarge in us-east-1c</errorMessage>
            <lifecycle>spot</lifecycle>
            <launchTemplateAndOverrides>
                <overrides>
                    <instanceType>c7g.4xlarge</instanceType>
                    <subnetId>subnet-333</subnetId>
                </overrides>
            </launchTemplateAndOverrides>
        </item>
    </errorSet>
</CreateFleetResponse>"#;

    let res = parse_create_fleet_xml(xml, "us-east-1", CapacityType::Spot, 1_768_480_500_000)
        .expect("parse multi-item fleetInstanceSet with partial error");
    assert_eq!(res.launched.len(), 3);
    assert_eq!(res.launched[0].instance_id, "i-01111111111111111");
    assert_eq!(res.launched[0].machine_type, "c7g.4xlarge");
    assert_eq!(res.launched[0].capacity_type, CapacityType::Spot);
    assert_eq!(res.launched[0].availability_zone, "us-east-1a");

    assert_eq!(res.launched[1].instance_id, "i-02222222222222222");
    assert_eq!(res.launched[1].machine_type, "c7g.4xlarge");
    assert_eq!(res.launched[1].capacity_type, CapacityType::Spot);
    assert_eq!(res.launched[1].availability_zone, "us-east-1a");

    assert_eq!(res.launched[2].instance_id, "i-03333333333333333");
    assert_eq!(res.launched[2].machine_type, "m7g.4xlarge");
    assert_eq!(res.launched[2].capacity_type, CapacityType::OnDemand);
    assert_eq!(res.launched[2].availability_zone, "us-east-1b");

    assert_eq!(res.insufficient_capacity.len(), 1);
    assert_eq!(res.insufficient_capacity[0].machine_type, "c7g.4xlarge");
    assert_eq!(
        res.insufficient_capacity[0].capacity_type,
        CapacityType::Spot
    );
    assert!(
        res.insufficient_capacity[0]
            .reason
            .contains("InsufficientInstanceCapacity")
    );
}

#[test]
fn build_create_fleet_params_uses_singular_tag_specification() {
    let cfg = Ec2FleetConfig::new(
        "us-east-1",
        "rvisor-smoke",
        "lt-061f8179ac29380c1",
        sample_catalog(),
        generous_quota(),
    );
    let req = FleetLaunchRequest {
        target_count: 1,
        candidate_machine_types: vec!["c7g.4xlarge".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "us-east-1".to_owned(),
        idempotency_token: "tok-smoke-1041".to_owned(),
    };

    let params = build_create_fleet_params(&cfg, &req).expect("build CreateFleet params");
    let map: BTreeMap<_, _> = params.iter().cloned().collect();

    assert_eq!(
        map.get("TagSpecification.1.ResourceType")
            .map(String::as_str),
        Some("instance")
    );
    assert_eq!(
        map.get("TagSpecification.1.Tag.1.Key").map(String::as_str),
        Some("rvisor:cluster")
    );
    assert_eq!(
        map.get("TagSpecification.1.Tag.1.Value")
            .map(String::as_str),
        Some("rvisor-smoke")
    );
    assert_eq!(
        map.get("TagSpecification.1.Tag.2.Key").map(String::as_str),
        Some("rvisor:region")
    );
    assert_eq!(
        map.get("TagSpecification.1.Tag.2.Value")
            .map(String::as_str),
        Some("us-east-1")
    );
    assert!(
        !params
            .iter()
            .any(|(k, _)| k.starts_with("TagSpecifications.")),
        "params must never contain plural TagSpecifications.*"
    );
}

#[test]
fn parse_create_fleet_xml_falls_back_to_instances_set_and_nested_az() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
    <fleetId>fleet-legacy-fallback</fleetId>
    <instancesSet>
        <item>
            <instanceType>c7g.4xlarge</instanceType>
            <lifecycle>on-demand</lifecycle>
            <instanceIds>
                <item>i-0fallback00000001</item>
            </instanceIds>
            <launchTemplateAndOverrides>
                <overrides>
                    <instanceType>c7g.4xlarge</instanceType>
                    <availabilityZone>us-west-2c</availabilityZone>
                </overrides>
            </launchTemplateAndOverrides>
        </item>
    </instancesSet>
</CreateFleetResponse>"#;

    let res = parse_create_fleet_xml(xml, "us-west-2", CapacityType::Spot, 1_768_480_600_000)
        .expect("parse fallback instancesSet XML");
    assert_eq!(res.launched.len(), 1);
    assert_eq!(res.launched[0].instance_id, "i-0fallback00000001");
    assert_eq!(res.launched[0].availability_zone, "us-west-2c");
    assert_eq!(res.launched[0].capacity_type, CapacityType::OnDemand);
}
