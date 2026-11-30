#![forbid(unsafe_code)]

//! Integration tests for `GcpSpotDriver`, multi-cloud metadata preemption parsers, and
//! `BurstingCloudRouter` (Part of #687, Sections 3 & 4).

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_autoscaler::bursting::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy,
};
use rvisor_infra_autoscaler::cloud::{NoticeSource, SpotAction};
use rvisor_infra_autoscaler::fleet_cloud::{
    BareMetalHostSlot, BareMetalReservationDriver, CapacityType, CloudDriver, CloudError,
    CloudInstance, CloudQuota, FleetLaunchRequest, MachineCatalogEntry, ManualClock,
    ProviderInstanceState, QuotaLimit, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::gcp_spot::{
    DEFAULT_AZURE_PREEMPT_NOTICE_MS, DEFAULT_GCP_PREEMPT_NOTICE_MS, GcpCredentials,
    GcpHttpResponse, GcpHttpTransport, GcpProvisioningModel, GcpSpotConfig, GcpSpotDriver,
    GcpTerminationAction, build_bulk_insert_body, build_delete_instance_path,
    parse_azure_scheduled_events, parse_bulk_insert_response, parse_gcp_preempted_metadata,
    parse_list_instances_response,
};
use rvisor_infra_autoscaler::json::parse_json;
use rvisor_protocol::HostArch;

// ============================================================================
// Test helpers & loopback mock GCE HTTP server
// ============================================================================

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
        hourly_cost_micros: 380_000,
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

fn bm_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry {
        machine_type: "bm.arm64.8c".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 8_000,
        ram_mib: 32_768,
        disk_mib: 204_800,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 130,
        numa_nodes: 1,
        supports_spot: false,
        supports_on_demand: true,
        hourly_cost_micros: 150_000,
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

#[derive(Clone, Debug)]
struct RecordedHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Clone, Debug)]
struct MockReply {
    status_line: &'static str,
    body: String,
    chunked: bool,
}

impl MockReply {
    fn json(status_line: &'static str, body: impl Into<String>) -> Self {
        Self {
            status_line,
            body: body.into(),
            chunked: false,
        }
    }
}

struct MockGceServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    replies: Arc<Mutex<VecDeque<MockReply>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockGceServer {
    fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback 127.0.0.1:0");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let replies_q = Arc::new(Mutex::new(VecDeque::from(replies)));

        let stop_bg = Arc::clone(&stop);
        let rec_bg = Arc::clone(&recorded);
        let rep_bg = Arc::clone(&replies_q);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        if let Some(req) = read_request(&stream) {
                            rec_bg.lock().unwrap().push(req);
                        }
                        let reply = rep_bg.lock().unwrap().pop_front().unwrap_or_else(|| {
                            MockReply::json(
                                "500 Internal Server Error",
                                r#"{"error":{"code":500,"message":"no queued mock reply"}}"#,
                            )
                        });
                        write_reply(stream, &reply);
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
            recorded,
            replies: replies_q,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn push_reply(&self, reply: MockReply) {
        self.replies.lock().unwrap().push_back(reply);
    }

    fn recorded(&self) -> Vec<RecordedHttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockGceServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<RecordedHttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).ok()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Some(RecordedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_reply(mut stream: TcpStream, reply: &MockReply) {
    let body_bytes = reply.body.as_bytes();
    if reply.chunked {
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            reply.status_line
        );
        let _ = stream.write_all(head.as_bytes());
        if !body_bytes.is_empty() {
            let _ = write!(stream, "{:x}\r\n", body_bytes.len());
            let _ = stream.write_all(body_bytes);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.status_line,
            body_bytes.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body_bytes);
    }
    let _ = stream.flush();
}

// ============================================================================
// 1. Loopback GCE Driver Tests
// ============================================================================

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
