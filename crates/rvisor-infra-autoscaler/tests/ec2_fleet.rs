#![forbid(unsafe_code)]

//! Integration tests for `AwsEc2FleetDriver` (Part of #687 §3, Roadmap Track B Step 9):
//! 1. Deterministic AWS SigV4 signing (with and without session token) and `Debug` redaction
//! 2. Real loopback mock EC2 Query API (`2016-11-15`) HTTP server (`127.0.0.1:0`, RAII `Drop`)
//!    testing `CreateFleet` (`Type=instant`), partial ICE fulfillment, `VcpuLimitExceeded`,
//!    paginated `DescribeInstances` with `rvisor:worker_id` tag extraction, and `TerminateInstances`
//! 3. End-to-end `AutoscalerCore` integration (`reconcile_startup`, scale-up, scale-down).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_autoscaler::ec2_fleet::{
    AwsCredentials, AwsEc2FleetDriver, Ec2FleetConfig, build_create_fleet_params,
    encode_form_params, parse_create_fleet_xml, sign_ec2_post_request,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, CloudDriver, CloudError, CloudQuota, FleetLaunchRequest, MachineCatalogEntry,
    ManualClock, ProviderInstanceState, QuotaLimit,
};
use rvisor_infra_autoscaler::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, DemandBucket, FleetDemandSnapshot, LeaseToken,
};
use rvisor_infra_autoscaler::state_machine::WorkerLifecycleState;
use rvisor_protocol::{HostArch, JobTier};

fn sample_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry {
            machine_type: "c7g.4xlarge".to_owned(),
            arch: HostArch::Arm64,
            cpu_millis: 16_000,
            ram_mib: 32_768,
            disk_mib: 204_800,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 120,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 580_000,
        },
        MachineCatalogEntry {
            machine_type: "m7g.4xlarge".to_owned(),
            arch: HostArch::Arm64,
            cpu_millis: 16_000,
            ram_mib: 65_536,
            disk_mib: 204_800,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 115,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 650_000,
        },
    ]
}

fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn test_creds() -> AwsCredentials {
    AwsCredentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    )
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    headers: BTreeMap<String, String>,
    body: String,
    params: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
struct MockHttpReply {
    status_line: &'static str,
    body: String,
    chunked: bool,
}

impl MockHttpReply {
    fn ok_xml(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            body: body.into(),
            chunked: false,
        }
    }

    fn ok_xml_chunked(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            body: body.into(),
            chunked: true,
        }
    }

    fn err_xml(status_line: &'static str, body: impl Into<String>) -> Self {
        Self {
            status_line,
            body: body.into(),
            chunked: false,
        }
    }
}

type MockHandler = Arc<dyn Fn(&RecordedRequest) -> MockHttpReply + Send + Sync>;

struct MockEc2Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl MockEc2Server {
    fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback port 0");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let recorded_bg = Arc::clone(&recorded);
        let join_handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let Some(req) = read_http_request(&mut stream) else {
                    continue;
                };
                recorded_bg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(req.clone());

                let reply = handler(&req);
                write_http_reply(&mut stream, &reply);
            }
        });

        Self {
            addr,
            stop,
            recorded,
            join_handle: Some(join_handle),
        }
    }

    fn endpoint_url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for MockEc2Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    let params = decode_form_params(&body);

    Some(RecordedRequest {
        headers,
        body,
        params,
    })
}

fn write_http_reply(stream: &mut TcpStream, reply: &MockHttpReply) {
    if reply.chunked {
        let header = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/xml; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            reply.status_line
        );
        let _ = stream.write_all(header.as_bytes());
        let bytes = reply.body.as_bytes();
        let mid = bytes.len() / 2;
        for chunk in [&bytes[..mid], &bytes[mid..]] {
            if !chunk.is_empty() {
                let _ = write!(stream, "{:x}\r\n", chunk.len());
                let _ = stream.write_all(chunk);
                let _ = stream.write_all(b"\r\n");
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let resp = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply.status_line,
            reply.body.len(),
            reply.body
        );
        let _ = stream.write_all(resp.as_bytes());
    }
    let _ = stream.flush();
}

fn decode_form_params(body: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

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
