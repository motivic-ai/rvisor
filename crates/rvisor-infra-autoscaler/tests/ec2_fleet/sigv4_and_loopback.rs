use rvisor_infra_autoscaler::ec2_fleet::{
    AwsEc2FleetDriver, Ec2FleetConfig, build_create_fleet_params, encode_form_params,
    sign_ec2_post_request,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, CloudDriver, CloudError, FleetLaunchRequest, ManualClock, ProviderInstanceState,
};
use std::sync::{Arc, Mutex};

use crate::harness::{MockEc2Server, MockHttpReply, generous_quota, sample_catalog, test_creds};

#[test]
fn sigv4_signing_is_deterministic_and_debug_redacts_secrets() {
    let creds = test_creds();
    let body = b"Action=DescribeInstances&Version=2016-11-15";
    // 2026-01-15T12:34:56Z -> unix secs 1_768_480_496
    let unix_secs = 1_768_480_496u64;

    let sig1 = sign_ec2_post_request(
        &creds,
        "us-west-2",
        "ec2.us-west-2.amazonaws.com",
        "/",
        body,
        unix_secs,
    );
    let sig2 = sign_ec2_post_request(
        &creds,
        "us-west-2",
        "ec2.us-west-2.amazonaws.com",
        "/",
        body,
        unix_secs,
    );

    assert_eq!(sig1, sig2);
    assert_eq!(sig1.amz_date, "20260115T123456Z");
    assert_eq!(
        sig1.content_sha256,
        "6171eb09865e32b0602af0f7957e26573a51f53caaedff02ff88883cb0275885"
    );
    assert!(sig1.security_token.is_none());
    assert_eq!(
        sig1.authorization,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260115/us-west-2/ec2/aws4_request, \
         SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, \
         Signature=c9bf50ff8f6059c7d3e62f13e3da50dc383a0f77b54dae50539fec81b969fa7d"
    );

    // With session token: signed headers include x-amz-security-token and signature changes.
    let sts_creds = creds
        .clone()
        .with_session_token("FwoGZXIvYXdzEBYaDSECRETTOKEN");
    let sig_sts = sign_ec2_post_request(
        &sts_creds,
        "us-west-2",
        "ec2.us-west-2.amazonaws.com",
        "/",
        body,
        unix_secs,
    );
    assert_eq!(
        sig_sts.security_token.as_deref(),
        Some("FwoGZXIvYXdzEBYaDSECRETTOKEN")
    );
    assert_eq!(
        sig_sts.authorization,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260115/us-west-2/ec2/aws4_request, \
         SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token, \
         Signature=7e2f5495bdd9233995ba3cd9467a8407f12c3606ea5b65c5349c75dc727c3e32"
    );
    assert_ne!(sig_sts.authorization, sig1.authorization);

    // Debug output MUST redact secret_access_key and session_token.
    let debug_str = format!("{sts_creds:?}");
    assert!(debug_str.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(debug_str.contains("[REDACTED]"));
    assert!(!debug_str.contains("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"));
    assert!(!debug_str.contains("FwoGZXIvYXdzEBYaDSECRETTOKEN"));
}

#[test]
fn loopback_mock_ec2_create_fleet_describe_paginated_and_terminate() {
    let scenario = Arc::new(Mutex::new("on-demand".to_owned()));
    let scenario_bg = Arc::clone(&scenario);

    let server = MockEc2Server::start(Arc::new(move |req| {
        let action = req.params.get("Action").map(String::as_str).unwrap_or("");
        match action {
            "CreateFleet" => {
                let mode = scenario_bg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                match mode.as_str() {
                    "on-demand" => MockHttpReply::ok_xml(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <fleetId>fleet-0001</fleetId>
  <fleetInstanceSet>
    <item>
      <availabilityZone>us-west-2a</availabilityZone>
      <instanceType>c7g.4xlarge</instanceType>
      <lifecycle>on-demand</lifecycle>
      <instanceIds>
        <item>i-0aaa1111111111111</item>
        <item>i-0aaa2222222222222</item>
      </instanceIds>
      <launchTemplateAndOverrides>
        <overrides>
          <instanceType>c7g.4xlarge</instanceType>
          <subnetId>subnet-aaa</subnetId>
        </overrides>
      </launchTemplateAndOverrides>
    </item>
  </fleetInstanceSet>
  <errorSet/>
</CreateFleetResponse>"#,
                    ),
                    "spot-partial" => MockHttpReply::ok_xml(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <fleetId>fleet-0002</fleetId>
  <fleetInstanceSet>
    <item>
      <availabilityZone>us-west-2b</availabilityZone>
      <instanceType>m7g.4xlarge</instanceType>
      <lifecycle>spot</lifecycle>
      <instanceIds>
        <item>i-0bbb1111111111111</item>
      </instanceIds>
      <launchTemplateAndOverrides>
        <overrides>
          <instanceType>m7g.4xlarge</instanceType>
          <subnetId>subnet-bbb</subnetId>
        </overrides>
      </launchTemplateAndOverrides>
    </item>
  </fleetInstanceSet>
  <errorSet>
    <item>
      <errorCode>InsufficientInstanceCapacity</errorCode>
      <errorMessage>We currently do not have sufficient c7g.4xlarge capacity</errorMessage>
      <lifecycle>spot</lifecycle>
      <launchTemplateAndOverrides>
        <overrides>
          <instanceType>c7g.4xlarge</instanceType>
          <subnetId>subnet-aaa</subnetId>
        </overrides>
      </launchTemplateAndOverrides>
    </item>
  </errorSet>
</CreateFleetResponse>"#,
                    ),
                    "vcpu-limit" => MockHttpReply::err_xml(
                        "400 Bad Request",
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
  <Errors>
    <Error>
      <Code>VcpuLimitExceeded</Code>
      <Message>You have requested more vCPU capacity than your current vCPU limit</Message>
    </Error>
  </Errors>
  <RequestID>req-vcpu-limit</RequestID>
</Response>"#,
                    ),
                    _ => MockHttpReply::err_xml("500 Internal Server Error", "unexpected scenario"),
                }
            }
            "DescribeInstances" => {
                if req.params.get("NextToken").map(String::as_str) == Some("page-2-token") {
                    MockHttpReply::ok_xml_chunked(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <reservationSet>
    <item>
      <instancesSet>
        <item>
          <instanceId>i-0bbb1111111111111</instanceId>
          <instanceType>m7g.4xlarge</instanceType>
          <instanceLifecycle>spot</instanceLifecycle>
          <instanceState><name>pending</name></instanceState>
          <placement><availabilityZone>us-west-2b</availabilityZone></placement>
          <launchTime>2026-01-15T12:35:00Z</launchTime>
          <tagSet>
            <item><key>rvisor:cluster</key><value>rvisor-prod</value></item>
          </tagSet>
        </item>
      </instancesSet>
    </item>
  </reservationSet>
</DescribeInstancesResponse>"#,
                    )
                } else {
                    MockHttpReply::ok_xml(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <reservationSet>
    <item>
      <instancesSet>
        <item>
          <instanceId>i-0aaa1111111111111</instanceId>
          <instanceType>c7g.4xlarge</instanceType>
          <instanceState><name>running</name></instanceState>
          <placement><availabilityZone>us-west-2a</availabilityZone></placement>
          <launchTime>2026-01-15T12:34:56Z</launchTime>
          <tagSet>
            <item><key>rvisor:cluster</key><value>rvisor-prod</value></item>
            <item><key>rvisor:worker_id</key><value>worker-arm64-01</value></item>
          </tagSet>
        </item>
      </instancesSet>
    </item>
  </reservationSet>
  <nextToken>page-2-token</nextToken>
</DescribeInstancesResponse>"#,
                    )
                }
            }
            "TerminateInstances" => MockHttpReply::ok_xml(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<TerminateInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <instancesSet>
    <item>
      <instanceId>i-0aaa1111111111111</instanceId>
      <currentState><name>shutting-down</name></currentState>
    </item>
    <item>
      <instanceId>i-0aaa2222222222222</instanceId>
      <currentState><name>shutting-down</name></currentState>
    </item>
  </instancesSet>
</TerminateInstancesResponse>"#,
            ),
            other => MockHttpReply::err_xml("400 Bad Request", format!("unknown action {other}")),
        }
    }));

    let mut cfg = Ec2FleetConfig::new(
        "us-west-2",
        "rvisor-prod",
        "lt-0123456789abcdef0",
        sample_catalog(),
        generous_quota(),
    );
    cfg.subnet_ids = vec!["subnet-aaa".to_owned(), "subnet-bbb".to_owned()];
    cfg.endpoint_url = Some(server.endpoint_url());

    let clock = Arc::new(ManualClock::new(1_768_480_496_000));
    let driver = AwsEc2FleetDriver::new(cfg.clone(), test_creds(), clock);

    assert_eq!(driver.provider(), "aws");
    assert_eq!(driver.region(), "us-west-2");

    // 1. Full on-demand launch.
    let od_req = FleetLaunchRequest {
        target_count: 2,
        candidate_machine_types: vec!["c7g.4xlarge".to_owned(), "m7g.4xlarge".to_owned()],
        capacity_type: CapacityType::OnDemand,
        region: "us-west-2".to_owned(),
        idempotency_token: "tok-od-001".to_owned(),
    };
    let od_res = driver.launch_fleet(&od_req).expect("on-demand launch");
    assert_eq!(od_res.launched.len(), 2);
    assert!(od_res.insufficient_capacity.is_empty());
    assert_eq!(od_res.launched[0].instance_id, "i-0aaa1111111111111");
    assert_eq!(od_res.launched[0].capacity_type, CapacityType::OnDemand);
    assert_eq!(od_res.launched[0].availability_zone, "us-west-2a");
    assert_eq!(
        od_res.launched[0].provider_state,
        ProviderInstanceState::Pending
    );

    // Local quota updated for 2 x 16 vCPU on-demand instances.
    let q_after_od = driver.quotas().expect("quotas");
    assert_eq!(q_after_od.on_demand.remaining_vcpus, 256 - 32);
    assert_eq!(q_after_od.on_demand.remaining_instances, 32 - 2);

    // Verify incoming HTTP headers & EC2 Query API parameters on the first request.
    let recorded = server.recorded();
    assert_eq!(recorded.len(), 1);
    let first = &recorded[0];
    assert!(
        first
            .headers
            .get("authorization")
            .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 "))
    );
    assert_eq!(
        first.headers.get("x-amz-date").map(String::as_str),
        Some("20260115T123456Z")
    );
    assert!(first.headers.contains_key("x-amz-content-sha256"));
    assert_eq!(
        first.params.get("Action").map(String::as_str),
        Some("CreateFleet")
    );
    assert_eq!(
        first.params.get("Version").map(String::as_str),
        Some("2016-11-15")
    );
    assert_eq!(
        first.params.get("Type").map(String::as_str),
        Some("instant")
    );
    assert_eq!(
        first.params.get("ClientToken").map(String::as_str),
        Some("tok-od-001")
    );
    assert_eq!(
        first
            .params
            .get("LaunchTemplateConfigs.1.Overrides.1.InstanceType")
            .map(String::as_str),
        Some("c7g.4xlarge")
    );
    assert_eq!(
        first
            .params
            .get("LaunchTemplateConfigs.1.Overrides.1.SubnetId")
            .map(String::as_str),
        Some("subnet-aaa")
    );
    assert_eq!(
        first
            .params
            .get("LaunchTemplateConfigs.1.Overrides.4.InstanceType")
            .map(String::as_str),
        Some("m7g.4xlarge")
    );
    assert_eq!(
        first
            .params
            .get("LaunchTemplateConfigs.1.Overrides.4.SubnetId")
            .map(String::as_str),
        Some("subnet-bbb")
    );
    assert_eq!(
        first
            .params
            .get("TagSpecification.1.ResourceType")
            .map(String::as_str),
        Some("instance")
    );
    assert_eq!(
        first
            .params
            .get("TagSpecification.1.Tag.1.Key")
            .map(String::as_str),
        Some("rvisor:cluster")
    );
    assert_eq!(
        first
            .params
            .get("TagSpecification.1.Tag.1.Value")
            .map(String::as_str),
        Some("rvisor-prod")
    );
    assert_eq!(
        first
            .params
            .get("TagSpecification.1.Tag.2.Key")
            .map(String::as_str),
        Some("rvisor:region")
    );
    assert_eq!(
        first
            .params
            .get("TagSpecification.1.Tag.2.Value")
            .map(String::as_str),
        Some("us-west-2")
    );
    assert!(
        !first
            .params
            .keys()
            .any(|k| k.starts_with("TagSpecifications.")),
        "EC2 CreateFleet Query API requires singular TagSpecification.1.*, never plural TagSpecifications.*"
    );

    // Verify form encoding matches build_create_fleet_params.
    let expected_body = encode_form_params(&build_create_fleet_params(&cfg, &od_req).unwrap());
    assert_eq!(first.body, expected_body);

    // 2. Spot launch with partial fulfillment + InsufficientInstanceCapacity errorSet.
    *scenario.lock().unwrap() = "spot-partial".to_owned();
    let spot_req = FleetLaunchRequest {
        target_count: 2,
        candidate_machine_types: vec!["c7g.4xlarge".to_owned(), "m7g.4xlarge".to_owned()],
        capacity_type: CapacityType::Spot,
        region: "us-west-2".to_owned(),
        idempotency_token: "tok-spot-002".to_owned(),
    };
    let spot_res = driver.launch_fleet(&spot_req).expect("spot partial launch");
    assert_eq!(spot_res.launched.len(), 1);
    assert_eq!(spot_res.launched[0].instance_id, "i-0bbb1111111111111");
    assert_eq!(spot_res.launched[0].capacity_type, CapacityType::Spot);
    assert_eq!(spot_res.insufficient_capacity.len(), 1);
    assert_eq!(
        spot_res.insufficient_capacity[0].machine_type,
        "c7g.4xlarge"
    );
    assert_eq!(
        spot_res.insufficient_capacity[0].capacity_type,
        CapacityType::Spot
    );
    assert!(
        spot_res.insufficient_capacity[0]
            .reason
            .contains("InsufficientInstanceCapacity")
    );

    // 3. Top-level VcpuLimitExceeded -> CloudError::QuotaExceeded.
    *scenario.lock().unwrap() = "vcpu-limit".to_owned();
    let err = driver
        .launch_fleet(&spot_req)
        .expect_err("vcpu limit should return QuotaExceeded");
    assert_eq!(
        err,
        CloudError::QuotaExceeded {
            capacity_type: CapacityType::Spot,
            requested: 2,
            available: 0,
        }
    );

    // 4. Paginated DescribeInstances (page 1 Content-Length, page 2 chunked) + worker_id tag.
    let listed = driver.list_instances().expect("list_instances");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].instance_id, "i-0aaa1111111111111");
    assert_eq!(listed[0].provider_state, ProviderInstanceState::Running);
    assert_eq!(listed[0].worker_id.as_deref(), Some("worker-arm64-01"));
    assert_eq!(listed[0].launched_at_unix_ms, 1_768_480_496_000);
    assert_eq!(listed[1].instance_id, "i-0bbb1111111111111");
    assert_eq!(listed[1].capacity_type, CapacityType::Spot);
    assert_eq!(listed[1].provider_state, ProviderInstanceState::Pending);
    assert_eq!(listed[1].worker_id, None);

    // 5. TerminateInstances returns accepted IDs and releases local quota bookkeeping.
    let term_ids = vec![
        "i-0aaa1111111111111".to_owned(),
        "i-0aaa2222222222222".to_owned(),
    ];
    let terminated = driver
        .terminate_instances(&term_ids)
        .expect("terminate_instances");
    assert_eq!(terminated, term_ids);

    let q_after_term = driver.quotas().expect("quotas after terminate");
    assert_eq!(q_after_term.on_demand.remaining_vcpus, 256);
    assert_eq!(q_after_term.on_demand.remaining_instances, 32);

    // Empty terminate is a no-op (no HTTP request issued).
    let before_count = server.recorded().len();
    assert!(driver.terminate_instances(&[]).unwrap().is_empty());
    assert_eq!(server.recorded().len(), before_count);
}
