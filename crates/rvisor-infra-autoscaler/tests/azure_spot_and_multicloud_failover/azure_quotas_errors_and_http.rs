use rvisor_infra_autoscaler::azure_spot::{
    AzureAuthConfig, AzureHttpResponse, AzureSpotDriver, classify_azure_error,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, CloudDriver, CloudError, FleetLaunchRequest, ManualClock, QuotaLimit,
};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::harness::{MockAzureTransport, default_azure_config, json_resp};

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
