#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_worker::imds::{
    AwsImdsV2Adapter, AzureMetadataConfig, AzureScheduledEventsAdapter, CloudMetadataAdapter,
    DEFAULT_AZURE_NOTICE_WINDOW_MS, DEFAULT_GCP_NOTICE_WINDOW_MS, GcpMetadataAdapter,
    GcpMetadataConfig, ImdsConfig, ImdsEndpoint, ImdsError, ImdsPollOutcome, MetadataProviderKind,
    MultiCloudMetadataPoller, parse_rfc1123_utc_unix_ms, parse_rfc3339_utc_unix_ms,
};

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

struct MockResponse {
    status_line: String,
    body: Vec<u8>,
}

impl MockResponse {
    fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status_line: "200 OK".into(),
            body: body.into(),
        }
    }

    fn status(status_line: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status_line: status_line.into(),
            body: body.into(),
        }
    }
}

type Handler = Arc<dyn Fn(&HttpRequest) -> MockResponse + Send + Sync>;

struct LoopbackHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackHttpServer {
    fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("set nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !srv_stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 2048];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") && raw.len() < 16 * 1024 {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                let mut lines = text.split("\r\n");
                let Some(first) = lines.next() else {
                    continue;
                };
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut headers = HashMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
                let req = HttpRequest {
                    method,
                    path,
                    headers,
                };
                let resp = handler(&req);
                let head = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.status_line,
                    resp.body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&resp.body);
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> ImdsEndpoint {
        ImdsEndpoint::parse(&format!("http://{}", self.addr)).expect("valid loopback endpoint")
    }
}

impl Drop for LoopbackHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn adapters_implement_send_sync_and_provider_kind() {
    assert_send_sync::<AwsImdsV2Adapter>();
    assert_send_sync::<GcpMetadataAdapter>();
    assert_send_sync::<AzureScheduledEventsAdapter>();
    assert_send_sync::<MultiCloudMetadataPoller>();
    assert_eq!(MetadataProviderKind::AwsImdsV2.to_string(), "aws-imdsv2");
    assert_eq!(
        MetadataProviderKind::GcpMetadata.to_string(),
        "gcp-metadata"
    );
    assert_eq!(
        MetadataProviderKind::AzureScheduledEvents.to_string(),
        "azure-scheduled-events"
    );
}

#[test]
fn aws_imdsv2_adapter_token_clear_and_spot_reclaim() {
    let token_fetches = Arc::new(AtomicUsize::new(0));
    let spot_action_body = Arc::new(Mutex::new(Option::<String>::None));

    let srv_tokens = Arc::clone(&token_fetches);
    let srv_action = Arc::clone(&spot_action_body);

    let server = LoopbackHttpServer::start(Arc::new(move |req| {
        if req.method == "PUT" && req.path == "/latest/api/token" {
            srv_tokens.fetch_add(1, Ordering::AcqRel);
            return MockResponse::ok("aws-tok-1");
        }
        if req
            .headers
            .get("x-aws-ec2-metadata-token")
            .map(String::as_str)
            != Some("aws-tok-1")
        {
            return MockResponse::status("401 Unauthorized", "");
        }
        if req.method == "GET" && req.path == "/latest/meta-data/spot/instance-action" {
            if let Some(body) = srv_action.lock().unwrap().as_ref() {
                return MockResponse::ok(body.as_bytes().to_vec());
            }
            return MockResponse::status("404 Not Found", "");
        }
        if req.method == "GET" && req.path == "/latest/meta-data/events/recommendations/rebalance" {
            return MockResponse::status("404 Not Found", "");
        }
        MockResponse::status("404 Not Found", "")
    }));

    let mut adapter = AwsImdsV2Adapter::new(ImdsConfig::new(server.endpoint(), 50, 120_000));
    assert_eq!(adapter.provider(), MetadataProviderKind::AwsImdsV2);

    let now_ms = parse_rfc3339_utc_unix_ms("2026-11-30T10:00:00Z").unwrap();

    // 404 clear poll.
    let clear = adapter.poll_once(now_ms).unwrap();
    assert_eq!(clear, ImdsPollOutcome::default());
    assert_eq!(token_fetches.load(Ordering::Acquire), 1);

    // 200 OK spot action notice 45s in the future.
    *spot_action_body.lock().unwrap() =
        Some(r#"{"action":"terminate","time":"2026-11-30T10:00:45Z"}"#.into());
    let outcome = adapter.poll_once(now_ms).unwrap();
    let reclaim = outcome.reclaim.expect("expected reclaim notice");
    assert_eq!(reclaim.action, "terminate");
    assert_eq!(reclaim.raw_time.as_deref(), Some("2026-11-30T10:00:45Z"));
    assert_eq!(reclaim.deadline_ms, 45_000);
    assert!(outcome.rebalance.is_none());
    // Token was cached across polls.
    assert_eq!(token_fetches.load(Ordering::Acquire), 1);
}

#[test]
fn gcp_metadata_adapter_header_preempted_and_maintenance_events() {
    #[derive(Clone)]
    struct GcpState {
        preempted: String,
        maintenance_status: Option<(String, String)>,
    }

    let state = Arc::new(Mutex::new(GcpState {
        preempted: "FALSE".into(),
        maintenance_status: Some(("200 OK".into(), "NONE".into())),
    }));
    let header_hits = Arc::new(AtomicUsize::new(0));

    let srv_state = Arc::clone(&state);
    let srv_hits = Arc::clone(&header_hits);

    let server = LoopbackHttpServer::start(Arc::new(move |req| {
        if req.headers.get("metadata-flavor").map(String::as_str) != Some("Google") {
            return MockResponse::status("403 Forbidden", "missing Metadata-Flavor header");
        }
        srv_hits.fetch_add(1, Ordering::AcqRel);

        let st = srv_state.lock().unwrap().clone();
        match req.path.as_str() {
            "/computeMetadata/v1/instance/preempted" => MockResponse::ok(st.preempted),
            "/computeMetadata/v1/instance/maintenance-event" => match st.maintenance_status {
                Some((status, body)) => MockResponse::status(&status, body),
                None => MockResponse::status("404 Not Found", ""),
            },
            _ => MockResponse::status("404 Not Found", ""),
        }
    }));

    let mut cfg = GcpMetadataConfig::new(server.endpoint());
    assert_eq!(cfg.notice_window_ms, DEFAULT_GCP_NOTICE_WINDOW_MS);
    cfg.notice_window_ms = 25_000;
    let mut adapter = GcpMetadataAdapter::new(cfg);
    assert_eq!(adapter.provider(), MetadataProviderKind::GcpMetadata);

    let now_ms = 1_796_032_800_000;

    // 1. FALSE + NONE -> clear.
    let clear = adapter.poll_once(now_ms).unwrap();
    assert_eq!(clear, ImdsPollOutcome::default());
    assert_eq!(header_hits.load(Ordering::Acquire), 2);

    // 2. TRUE -> ReclaimNotice with configured notice window.
    state.lock().unwrap().preempted = "TRUE\n".into();
    let preempted = adapter.poll_once(now_ms).unwrap();
    let reclaim = preempted.reclaim.expect("expected GCP reclaim notice");
    assert_eq!(reclaim.action, "terminate");
    assert_eq!(reclaim.deadline_ms, 25_000);
    assert!(preempted.rebalance.is_none());

    // 3. TRUE + maintenance-event 500 -> reclaim notice must not be discarded.
    state.lock().unwrap().maintenance_status =
        Some(("500 Internal Server Error".into(), "boom".into()));
    let preserved = adapter.poll_once(now_ms).unwrap();
    assert_eq!(
        preserved.reclaim.as_ref().map(|r| r.deadline_ms),
        Some(25_000)
    );

    // 4. FALSE + TERMINATE_ON_HOST_MAINTENANCE -> ReclaimNotice.
    {
        let mut st = state.lock().unwrap();
        st.preempted = "false".into();
        st.maintenance_status = Some(("200 OK".into(), "TERMINATE_ON_HOST_MAINTENANCE".into()));
    }
    let maint_term = adapter.poll_once(now_ms).unwrap();
    let reclaim = maint_term
        .reclaim
        .expect("expected reclaim notice from TERMINATE_ON_HOST_MAINTENANCE");
    assert_eq!(reclaim.action, "terminate");
    assert_eq!(reclaim.deadline_ms, 25_000);

    // 5. FALSE + MIGRATE_ON_HOST_MAINTENANCE -> RebalanceNotice.
    state.lock().unwrap().maintenance_status =
        Some(("200 OK".into(), "MIGRATE_ON_HOST_MAINTENANCE".into()));
    let maint_mig = adapter.poll_once(now_ms).unwrap();
    assert!(maint_mig.reclaim.is_none());
    assert!(maint_mig.rebalance.is_some());
}

#[test]
fn azure_scheduled_events_adapter_header_events_and_error_handling() {
    let response = Arc::new(Mutex::new((
        "200 OK".to_owned(),
        r#"{"DocumentIncarnation":1,"Events":[]}"#.as_bytes().to_vec(),
    )));
    let header_hits = Arc::new(AtomicUsize::new(0));

    let srv_resp = Arc::clone(&response);
    let srv_hits = Arc::clone(&header_hits);

    let server = LoopbackHttpServer::start(Arc::new(move |req| {
        if req.headers.get("metadata").map(String::as_str) != Some("true") {
            return MockResponse::status("400 Bad Request", "missing Metadata: true header");
        }
        if req.path != "/metadata/scheduledevents?api-version=2020-07-01" {
            return MockResponse::status("404 Not Found", "");
        }
        srv_hits.fetch_add(1, Ordering::AcqRel);
        let (status, body) = srv_resp.lock().unwrap().clone();
        MockResponse::status(&status, body)
    }));

    let cfg = AzureMetadataConfig::new(server.endpoint());
    assert_eq!(cfg.default_notice_window_ms, DEFAULT_AZURE_NOTICE_WINDOW_MS);
    let mut adapter = AzureScheduledEventsAdapter::new(cfg);
    assert_eq!(
        adapter.provider(),
        MetadataProviderKind::AzureScheduledEvents
    );

    let now_ms = parse_rfc1123_utc_unix_ms("Mon, 30 Nov 2026 10:00:00 GMT").unwrap();
    assert_eq!(
        now_ms,
        parse_rfc3339_utc_unix_ms("2026-11-30T10:00:00Z").unwrap()
    );

    // 1. Empty Events -> clear.
    let clear = adapter.poll_once(now_ms).unwrap();
    assert_eq!(clear, ImdsPollOutcome::default());
    assert_eq!(header_hits.load(Ordering::Acquire), 1);

    // 2. 404 -> clear.
    *response.lock().unwrap() = ("404 Not Found".into(), Vec::new());
    let not_found = adapter.poll_once(now_ms).unwrap();
    assert_eq!(not_found, ImdsPollOutcome::default());

    // 3. Preempt with RFC-1123 NotBefore 20s ahead -> ReclaimNotice(deadline_ms = 20_000).
    let preempt_json = r#"{
        "DocumentIncarnation": 2,
        "Events": [
            {
                "EventId": "ev-1",
                "EventStatus": "Scheduled",
                "EventType": "Preempt",
                "ResourceType": "VirtualMachine",
                "Resources": ["vm-1"],
                "NotBefore": "Mon, 30 Nov 2026 10:00:20 GMT",
                "DurationInSeconds": 30
            }
        ]
    }"#;
    *response.lock().unwrap() = ("200 OK".into(), preempt_json.as_bytes().to_vec());
    let preempt = adapter.poll_once(now_ms).unwrap();
    let reclaim = preempt.reclaim.expect("expected Azure preempt notice");
    assert_eq!(reclaim.action, "preempt");
    assert_eq!(
        reclaim.raw_time.as_deref(),
        Some("Mon, 30 Nov 2026 10:00:20 GMT")
    );
    assert_eq!(reclaim.deadline_ms, 20_000);
    assert!(preempt.rebalance.is_none());

    // 4. Reboot -> RebalanceNotice (and Completed Preempt is ignored).
    let reboot_json = r#"{
        "DocumentIncarnation": 3,
        "Events": [
            {
                "EventId": "ev-done",
                "EventStatus": "Completed",
                "EventType": "Preempt",
                "NotBefore": "Mon, 30 Nov 2026 10:00:05 GMT"
            },
            {
                "EventId": "ev-2",
                "EventStatus": "Scheduled",
                "EventType": "Reboot",
                "NotBefore": "2026-11-30T10:05:00Z"
            }
        ]
    }"#;
    *response.lock().unwrap() = ("200 OK".into(), reboot_json.as_bytes().to_vec());
    let reboot = adapter.poll_once(now_ms).unwrap();
    assert!(reboot.reclaim.is_none());
    let rebalance = reboot.rebalance.expect("expected Azure rebalance notice");
    assert_eq!(
        rebalance.notice_time.as_deref(),
        Some("2026-11-30T10:05:00Z")
    );

    // 5. Terminate without NotBefore falls back to default_notice_window_ms (30_000).
    let term_json = r#"{"DocumentIncarnation":4,"Events":[{"EventType":"Terminate"}]}"#;
    *response.lock().unwrap() = ("200 OK".into(), term_json.as_bytes().to_vec());
    let term = adapter.poll_once(now_ms).unwrap();
    let reclaim = term.reclaim.expect("expected Azure terminate notice");
    assert_eq!(reclaim.action, "terminate");
    assert_eq!(reclaim.deadline_ms, DEFAULT_AZURE_NOTICE_WINDOW_MS);

    // 6. Malformed JSON -> typed ImdsError::Protocol (no panic).
    *response.lock().unwrap() = ("200 OK".into(), b"{\"Events\": [{\"EventType\":".to_vec());
    assert!(matches!(
        adapter.poll_once(now_ms),
        Err(ImdsError::Protocol(_))
    ));

    // 7. Deeply nested JSON -> typed ImdsError::Protocol (no stack overflow).
    let mut deep = String::from(r#"{"Extra":"#);
    for _ in 0..64 {
        deep.push('[');
    }
    for _ in 0..64 {
        deep.push(']');
    }
    deep.push_str(r#","Events":[]}"#);
    *response.lock().unwrap() = ("200 OK".into(), deep.into_bytes());
    assert!(matches!(
        adapter.poll_once(now_ms),
        Err(ImdsError::Protocol(_))
    ));

    // 8. Oversized response (> 64 KiB) -> typed ImdsError::Protocol (no panic).
    let oversized = vec![b' '; 70 * 1024];
    *response.lock().unwrap() = ("200 OK".into(), oversized);
    assert!(matches!(
        adapter.poll_once(now_ms),
        Err(ImdsError::Protocol(_))
    ));
}

#[test]
fn multi_cloud_metadata_poller_dispatches_across_aws_gcp_and_azure() {
    let server = LoopbackHttpServer::start(Arc::new(|req| {
        if req.method == "PUT" && req.path == "/latest/api/token" {
            return MockResponse::ok("poly-tok");
        }
        if req.path == "/latest/meta-data/spot/instance-action" {
            return MockResponse::ok(r#"{"action":"terminate","time":"2026-11-30T10:01:00Z"}"#);
        }
        if req.path == "/computeMetadata/v1/instance/preempted"
            && req.headers.get("metadata-flavor").map(String::as_str) == Some("Google")
        {
            return MockResponse::ok("TRUE");
        }
        if req.path == "/metadata/scheduledevents?api-version=2020-07-01"
            && req.headers.get("metadata").map(String::as_str) == Some("true")
        {
            return MockResponse::ok(
                r#"{"DocumentIncarnation":1,"Events":[{"EventType":"Freeze","NotBefore":"Mon, 30 Nov 2026 10:02:00 GMT"}]}"#,
            );
        }
        MockResponse::status("404 Not Found", "")
    }));

    let now_ms = parse_rfc3339_utc_unix_ms("2026-11-30T10:00:00Z").unwrap();
    let mut pollers = [
        MultiCloudMetadataPoller::aws(ImdsConfig::new(server.endpoint(), 50, 120_000)),
        MultiCloudMetadataPoller::gcp(GcpMetadataConfig::new(server.endpoint())),
        MultiCloudMetadataPoller::azure(AzureMetadataConfig::new(server.endpoint())),
    ];

    let kinds: Vec<MetadataProviderKind> =
        pollers.iter().map(CloudMetadataAdapter::provider).collect();
    assert_eq!(
        kinds,
        vec![
            MetadataProviderKind::AwsImdsV2,
            MetadataProviderKind::GcpMetadata,
            MetadataProviderKind::AzureScheduledEvents,
        ]
    );

    let outcomes: Vec<ImdsPollOutcome> = pollers
        .iter_mut()
        .map(|p| {
            let adapter: &mut dyn CloudMetadataAdapter = p;
            adapter.poll_once(now_ms).unwrap()
        })
        .collect();

    assert_eq!(outcomes[0].reclaim.as_ref().unwrap().deadline_ms, 60_000);
    assert_eq!(
        outcomes[1].reclaim.as_ref().unwrap().deadline_ms,
        DEFAULT_GCP_NOTICE_WINDOW_MS
    );
    assert!(outcomes[2].reclaim.is_none());
    assert_eq!(
        outcomes[2]
            .rebalance
            .as_ref()
            .and_then(|r| r.notice_time.as_deref()),
        Some("Mon, 30 Nov 2026 10:02:00 GMT")
    );
}
