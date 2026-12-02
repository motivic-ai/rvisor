#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_autoscaler::{
    AutoscalerError, ClassSignals, FleetSignals, FunctionDiscoveryClient, FunctionDiscoveryConfig,
    FunctionDiscoveryError, FunctionSyncReport, PoolAutoscaler, PoolLoad, PoolReason,
    PoolScalerConfig, PoolSignals, PoolSpec, function_pool_id, parse_functions_snapshot,
};
use rvisor_protocol::{JobRuntime, JobTier};

/// Canned response action executed by [`MockApiServer`] for one accepted connection.
#[derive(Clone, Debug)]
enum MockAction {
    /// Send raw bytes and close the socket.
    Raw(Vec<u8>),
    /// Drop the accepted socket immediately without writing any bytes.
    CloseImmediately,
}

/// Captured HTTP request received by [`MockApiServer`].
#[derive(Clone, Debug)]
struct CapturedRequest {
    request_line: String,
    headers: BTreeMap<String, String>,
}

/// Ephemeral `127.0.0.1:0` HTTP/1.1 test server with deterministic RAII teardown.
struct MockApiServer {
    addr: SocketAddr,
    actions: Arc<Mutex<VecDeque<MockAction>>>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockApiServer {
    fn start(initial_actions: Vec<MockAction>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral 127.0.0.1:0");
        let addr = listener.local_addr().expect("listener local_addr");
        let actions = Arc::new(Mutex::new(VecDeque::from(initial_actions)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let actions_bg = Arc::clone(&actions);
        let captured_bg = Arc::clone(&captured);
        let shutdown_bg = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while let Ok((mut stream, _peer)) = listener.accept() {
                if shutdown_bg.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                if let Some(req) = read_http_request(&mut stream) {
                    captured_bg.lock().unwrap().push(req);
                }

                let action = actions_bg
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(MockAction::CloseImmediately);
                match action {
                    MockAction::Raw(bytes) => {
                        let _ = stream.write_all(&bytes);
                        let _ = stream.flush();
                    }
                    MockAction::CloseImmediately => {}
                }
            }
        });

        Self {
            addr,
            actions,
            captured,
            shutdown,
            handle: Some(handle),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn push_action(&self, action: MockAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Unblock `listener.accept()` deterministically with a local wakeup connection.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some(CapturedRequest {
        request_line,
        headers,
    })
}

fn http_ok_content_length(body: &str) -> MockAction {
    let raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    MockAction::Raw(raw.into_bytes())
}

fn http_ok_chunked(chunks: &[&str]) -> MockAction {
    let mut raw = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    );
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx == 0 {
            // Exercise chunk-extension handling as well.
            raw.push_str(&format!("{:x};ext=1\r\n{}\r\n", chunk.len(), chunk));
        } else {
            raw.push_str(&format!("{:x}\r\n{}\r\n", chunk.len(), chunk));
        }
    }
    raw.push_str("0\r\nX-Trailer: ok\r\n\r\n");
    MockAction::Raw(raw.into_bytes())
}

fn http_status(status: u16, reason: &str, body: &str) -> MockAction {
    let raw = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    MockAction::Raw(raw.into_bytes())
}

#[allow(clippy::too_many_arguments)]
fn fn_json(
    name: &str,
    tenant_id: u64,
    queue_object_id: u64,
    shape_class: u32,
    tier: &str,
    runtime: &str,
    target_concurrency: u32,
    min_replicas: u32,
    max_replicas: u32,
    scaleup_window_ms: u64,
) -> String {
    format!(
        r#"{{
            "name": "{name}",
            "tenant_id": {tenant_id},
            "revision": 1,
            "current": true,
            "image": "ubuntu:24.04",
            "spec_digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "queue_object_id": {queue_object_id},
            "shape_class": {shape_class},
            "cpu_millis": 1000,
            "memory_mib": 512,
            "tier": "{tier}",
            "runtime": "{runtime}",
            "target_concurrency": {target_concurrency},
            "max_concurrency": {target_concurrency},
            "min_replicas": {min_replicas},
            "max_replicas": {max_replicas},
            "buffer_replicas": 1,
            "scaleup_window_ms": {scaleup_window_ms},
            "scaledown_window_ms": 60000,
            "stale_after_ms": 30000,
            "queue_age_target_ms": 5000,
            "created_at_unix_ms": 1700000000000,
            "updated_at_unix_ms": 1700000000500
        }}"#
    )
}

fn make_config(addr: SocketAddr, token: Option<&str>) -> FunctionDiscoveryConfig {
    FunctionDiscoveryConfig {
        api_addr: addr,
        admin_token: token.map(str::to_owned),
        connect_timeout: Duration::from_secs(2),
        io_timeout: Duration::from_secs(2),
        max_response_bytes: 1024 * 1024,
    }
}

fn fn_signal(queued: u64, ready: u32, at: Instant) -> PoolSignals {
    PoolSignals {
        load: PoolLoad::Function {
            queued,
            in_flight: 0,
            oldest_queued_age: None,
        },
        ready_replicas: ready,
        starting_replicas: 0,
        draining_replicas: 0,
        sampled_at: at,
    }
}

#[test]
fn initial_sync_discovers_multi_tenant_functions_verifies_auth_and_queue_bindings() {
    // Include full 64-bit IDs (> 2^53) to verify exact integer parsing without f64 loss.
    let big_tenant: u64 = 0x1234_5678_9abc_def1;
    let big_queue: u64 = u64::MAX - 7;

    let body = format!(
        r#"{{"functions": [{}, {}, {}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            4,
            0,
            16,
            15_000
        ),
        fn_json(
            "transcode",
            big_tenant,
            big_queue,
            3,
            "spot",
            "bare",
            2,
            1,
            8,
            0
        ),
        fn_json("nightly-etl", 42, 3003, 4, "batch", "rvisor", 1, 0, 4, 0),
    );

    let server = MockApiServer::start(vec![http_ok_content_length(&body)]);
    let mut client =
        FunctionDiscoveryClient::new(make_config(server.addr(), Some("super-secret-admin-key")))
            .expect("valid config");
    let mut autoscaler = PoolAutoscaler::new();

    let report = client.reconcile(&mut autoscaler).expect("initial sync");
    assert_eq!(
        report,
        FunctionSyncReport {
            discovered: 3,
            added: 3,
            updated: 0,
            unchanged: 0,
            removed: 0,
        }
    );

    // Verify request line, Bearer token, and Connection: close header.
    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].request_line, "GET /v1/internal/functions HTTP/1.1");
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer super-secret-admin-key")
    );
    assert_eq!(
        reqs[0].headers.get("connection").map(String::as_str),
        Some("close")
    );

    // Verify managed_functions and queue_bindings expose exact IDs, tiers, and runtimes.
    let id_resize = function_pool_id(7, "resize-thumb", 1);
    let id_transcode = function_pool_id(big_tenant, "transcode", 1);
    let id_etl = function_pool_id(42, "nightly-etl", 1);

    let bindings = client.queue_bindings();
    assert_eq!(bindings.len(), 3);
    assert_eq!(bindings[&id_resize].queue_object_id, 1001);
    assert_eq!(bindings[&id_resize].function.tier, JobTier::OnDemand);
    assert_eq!(bindings[&id_resize].function.runtime, JobRuntime::Rvisor);
    assert_eq!(bindings[&id_transcode].queue_object_id, big_queue);
    assert_eq!(bindings[&id_transcode].function.tenant_id, big_tenant);
    assert_eq!(bindings[&id_transcode].function.tier, JobTier::Spot);
    assert_eq!(bindings[&id_transcode].function.runtime, JobRuntime::Bare);
    assert_eq!(bindings[&id_etl].queue_object_id, 3003);
    assert_eq!(bindings[&id_etl].function.tier, JobTier::Batch);

    // Verify pools are live in PoolAutoscaler and feed replica demand into FleetSignals.
    let now = Instant::now();
    let mut fleet = FleetSignals::new(0);
    let signals = BTreeMap::from([
        (id_resize.clone(), fn_signal(8, 0, now)),
        (id_transcode.clone(), fn_signal(4, 0, now)),
    ]);
    let decisions = autoscaler.tick(now, &signals, &mut fleet);
    assert_eq!(decisions[&id_resize].desired_replicas, 3); // ceil(8/4) + 1 buffer = 3
    assert_eq!(decisions[&id_resize].reason, PoolReason::ScaleFromZero);
    assert_eq!(decisions[&id_transcode].desired_replicas, 3); // ceil(4/2) + 1 buffer = 3
    assert_eq!(fleet.classes[&2].queue_depth, 3);
    assert_eq!(fleet.classes[&3].queue_depth, 3);
}

#[test]
fn live_update_preserves_history_and_deletion_leaves_unrelated_service_pools_untouched() {
    let initial_body = format!(
        r#"{{"functions": [{}, {}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            4,
            0,
            8,
            10_000
        ),
        fn_json("ephemeral-fn", 7, 1002, 2, "spot", "rvisor", 2, 0, 4, 0),
    );
    // Second snapshot: resize-thumb changes target_concurrency 4->2 and max_replicas 8->20,
    // while ephemeral-fn is deleted.
    let updated_body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            2,
            0,
            20,
            10_000
        ),
    );

    let server = MockApiServer::start(vec![
        http_ok_content_length(&initial_body),
        http_ok_content_length(&updated_body),
    ]);
    let mut client =
        FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid config");
    let mut autoscaler = PoolAutoscaler::new();

    // Register an unrelated service pool before any function sync.
    autoscaler
        .upsert_pool(
            "svc:api-gateway",
            PoolSpec {
                config: PoolScalerConfig::default(),
                shape_class: 9,
                replica_cpu_millis: 500,
                replica_memory_mib: 256,
            },
        )
        .expect("register service pool");

    let r1 = client.reconcile(&mut autoscaler).expect("sync 1");
    assert_eq!(r1.added, 2);
    assert_eq!(r1.removed, 0);

    let id_resize = function_pool_id(7, "resize-thumb", 1);
    let id_ephemeral = function_pool_id(7, "ephemeral-fn", 1);

    // Seed PoolScaler history on resize-thumb at t0 (scaleup_window = 10s, ready = 1, queued = 8).
    // At t0, demand > current, so it is held by the 10s scaleup window.
    let t0 = Instant::now();
    let mut fleet = FleetSignals::new(0);
    let d0 = autoscaler.tick(
        t0,
        &BTreeMap::from([(id_resize.clone(), fn_signal(8, 1, t0))]),
        &mut fleet,
    );
    assert_eq!(d0[&id_resize].reason, PoolReason::HeldByScaleUpWindow);

    // Reconcile live update + deletion.
    let r2 = client.reconcile(&mut autoscaler).expect("sync 2");
    assert_eq!(
        r2,
        FunctionSyncReport {
            discovered: 1,
            added: 0,
            updated: 1,
            unchanged: 0,
            removed: 1,
        }
    );

    // At t0 + 10s, because PoolScaler history was preserved across in-place upsert_pool(),
    // the 10s scaleup_window is ALREADY satisfied!
    // Old demand at t0 was ceil(8/4)+1 = 3; new demand at t0+10s with target_concurrency=2 is ceil(8/2)+1 = 5.
    // Window min is 3 (> current 1), so it scales up immediately instead of restarting the window!
    let t1 = t0 + Duration::from_secs(10);
    let mut fleet2 = FleetSignals::new(0);
    let signals2 = BTreeMap::from([
        (id_resize.clone(), fn_signal(8, 1, t1)),
        (id_ephemeral.clone(), fn_signal(10, 0, t1)),
        (
            "svc:api-gateway".to_owned(),
            PoolSignals {
                load: PoolLoad::Service {
                    in_flight_requests: 3,
                    held_requests: 0,
                    rejected_auth: 0,
                },
                ready_replicas: 0,
                starting_replicas: 0,
                draining_replicas: 0,
                sampled_at: t1,
            },
        ),
    ]);
    let decisions2 = autoscaler.tick(t1, &signals2, &mut fleet2);

    assert_eq!(decisions2[&id_resize].reason, PoolReason::ScaleUp);
    assert_eq!(decisions2[&id_resize].demand_replicas, 5);
    assert_eq!(decisions2[&id_resize].desired_replicas, 3);
    // Deleted function pool is gone from PoolAutoscaler and managed_functions.
    assert!(!decisions2.contains_key(&id_ephemeral));
    assert!(!client.managed_functions().contains_key(&id_ephemeral));
    // Unrelated service pool is completely untouched!
    assert_eq!(decisions2["svc:api-gateway"].desired_replicas, 3);
    assert_eq!(fleet2.classes[&9].queue_depth, 3);
}

#[test]
fn fail_safe_on_errors_never_wipes_previously_synced_pools() {
    let initial_body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            4,
            0,
            16,
            0
        ),
    );
    // Invalid pool config snapshot (min_replicas=10 > max_replicas=2)
    let invalid_pool_body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            4,
            10,
            2,
            0
        ),
    );
    // Oversized body (> 256 bytes limit configured below)
    let oversized_body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json(
            "resize-thumb",
            7,
            1001,
            2,
            "on-demand",
            "rvisor",
            4,
            0,
            16,
            0
        ),
    );

    let server = MockApiServer::start(vec![
        http_ok_content_length(&initial_body),
        http_status(503, "Service Unavailable", "overloaded"),
        http_status(401, "Unauthorized", "bad token"),
        http_ok_content_length(r#"{"functions": [{"name": "broken""#), // truncated JSON
        MockAction::CloseImmediately,                                  // closed socket
        http_ok_content_length(&invalid_pool_body),
    ]);

    let mut client =
        FunctionDiscoveryClient::new(make_config(server.addr(), Some("tok"))).expect("valid");
    let mut autoscaler = PoolAutoscaler::new();

    let id_resize = function_pool_id(7, "resize-thumb", 1);

    // 1. Successful initial sync.
    assert_eq!(client.reconcile(&mut autoscaler).unwrap().added, 1);

    // 2. 503 Service Unavailable -> Err, pool intact.
    let err = client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::UnexpectedStatus { status: 503, .. }
    ));

    // 3. 401 Unauthorized -> Err, pool intact.
    let err = client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::UnexpectedStatus { status: 401, .. }
    ));

    // 4. Truncated/corrupt JSON -> Err, pool intact.
    let err = client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(err, FunctionDiscoveryError::Parse(_)));

    // 5. Closed socket -> Err, pool intact.
    let err = client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(err, FunctionDiscoveryError::Transport(_)));

    // 6. Invalid PoolScalerConfig (min > max) -> Err, pool intact.
    let err = client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::InvalidPoolConfig { .. }
    ));

    // 7. Oversized response (> max_response_bytes) -> Err, pool intact.
    let small_server = MockApiServer::start(vec![http_ok_content_length(&oversized_body)]);
    let mut small_cfg = make_config(small_server.addr(), None);
    small_cfg.max_response_bytes = 64;
    let mut small_client = FunctionDiscoveryClient::new(small_cfg).expect("valid");
    let err = small_client.reconcile(&mut autoscaler).unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::ResponseTooLarge { limit: 64 }
    ));

    // Verify the originally synced pool is STILL present and functional in PoolAutoscaler.
    assert!(client.managed_functions().contains_key(&id_resize));
    let now = Instant::now();
    let mut fleet = FleetSignals::new(0);
    let decisions = autoscaler.tick(
        now,
        &BTreeMap::from([(id_resize.clone(), fn_signal(4, 0, now))]),
        &mut fleet,
    );
    assert_eq!(decisions[&id_resize].desired_replicas, 2); // ceil(4/4) + 1 buffer
    assert_eq!(
        fleet
            .classes
            .get(&2)
            .unwrap_or(&ClassSignals::empty(2))
            .queue_depth,
        2
    );
}

#[test]
fn chunked_content_length_and_close_delimited_bodies_decode_cleanly() {
    let body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("img-proc", 9, 5555, 1, "on-demand", "rvisor", 2, 0, 10, 0),
    );
    let mid = body.len() / 2;
    let (part1, part2) = body.split_at(mid);

    let close_delimited = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
    );

    let server = MockApiServer::start(vec![
        http_ok_chunked(&[part1, part2]),
        http_ok_content_length(&body),
        MockAction::Raw(close_delimited.into_bytes()),
    ]);

    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let f_chunked = client.fetch().expect("chunked decode");
    let f_cl = client.fetch().expect("content-length decode");
    let f_close = client.fetch().expect("close-delimited decode");

    assert_eq!(f_chunked.len(), 1);
    assert_eq!(f_chunked, f_cl);
    assert_eq!(f_chunked, f_close);
    assert_eq!(f_chunked[0].name, "img-proc");
    assert_eq!(f_chunked[0].queue_object_id, 5555);

    // Also verify chunked response exceeding max_response_bytes is rejected before allocating.
    server.push_action(http_ok_chunked(&[part1, part2]));
    let mut small_cfg = make_config(server.addr(), None);
    small_cfg.max_response_bytes = 32;
    let small_client = FunctionDiscoveryClient::new(small_cfg).expect("valid");
    let err = small_client.fetch().unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::ResponseTooLarge { limit: 32 }
    ));
}

#[test]
fn rejects_header_injection_unknown_tier_runtime_and_duplicates() {
    let dummy_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();

    // Header injection via CR/LF in admin_token is rejected at construction.
    for bad_token in [
        "abc\r\nX-Injected: yes",
        "abc\ndef",
        "abc\rdef",
        "abc\0def",
        "",
    ] {
        let err = FunctionDiscoveryClient::new(make_config(dummy_addr, Some(bad_token)))
            .expect_err("must reject unsafe admin_token");
        assert!(matches!(err, FunctionDiscoveryError::InvalidConfig(_)));
    }

    let bad_tier = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("f1", 1, 100, 1, "preemptible", "rvisor", 1, 0, 4, 0),
    );
    let bad_runtime = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("f1", 1, 100, 1, "on-demand", "firecracker", 1, 0, 4, 0),
    );
    let duplicate_fn = format!(
        r#"{{"functions": [{}, {}]}}"#,
        fn_json("dup", 7, 100, 1, "on-demand", "rvisor", 1, 0, 4, 0),
        fn_json("dup", 7, 200, 1, "spot", "rvisor", 2, 0, 8, 0),
    );

    let server = MockApiServer::start(vec![
        http_ok_content_length(&bad_tier),
        http_ok_content_length(&bad_runtime),
        http_ok_content_length(&duplicate_fn),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let err_tier = client.fetch().unwrap_err();
    assert!(matches!(err_tier, FunctionDiscoveryError::Parse(msg) if msg.contains("tier")));

    let err_runtime = client.fetch().unwrap_err();
    assert!(matches!(err_runtime, FunctionDiscoveryError::Parse(msg) if msg.contains("runtime")));

    let err_dup = client.fetch().unwrap_err();
    assert!(matches!(err_dup, FunctionDiscoveryError::Parse(msg) if msg.contains("duplicate")));
}

#[test]
fn optional_fields_may_be_null_or_omitted_and_spec_digest_matches_api_contract() {
    let minimal_body = r#"{
        "functions": [
            {
                "name": "minimal-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "image": null,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "queue_age_target_ms": null,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let prefixed_digest_body = r#"{
        "functions": [
            {
                "name": "prefixed-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "sha256:abcd",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let empty_digest_body = r#"{
        "functions": [
            {
                "name": "empty-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let whitespace_digest_body = r#"{
        "functions": [
            {
                "name": "whitespace-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "   ",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;

    let server = MockApiServer::start(vec![
        http_ok_content_length(minimal_body),
        http_ok_content_length(prefixed_digest_body),
        http_ok_content_length(empty_digest_body),
        http_ok_content_length(whitespace_digest_body),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let funcs = client.fetch().expect("minimal optional fields");
    assert_eq!(funcs.len(), 1);
    assert_eq!(funcs[0].image, None);
    assert_eq!(funcs[0].spec_digest, None);
    assert_eq!(funcs[0].queue_age_target_ms, None);

    let prefixed = client
        .fetch()
        .expect("sha256:abcd spec_digest must succeed");
    assert_eq!(prefixed.len(), 1);
    assert_eq!(prefixed[0].spec_digest.as_deref(), Some("sha256:abcd"));

    let err_empty = client.fetch().unwrap_err();
    assert!(matches!(err_empty, FunctionDiscoveryError::Parse(msg) if msg.contains("spec_digest")));

    let err_ws = client.fetch().unwrap_err();
    assert!(matches!(err_ws, FunctionDiscoveryError::Parse(msg) if msg.contains("spec_digest")));
}

#[test]
fn rejects_json_nesting_depth_overflow_and_invalid_u64_numbers() {
    let deep = format!("{}{}", "[".repeat(40), "]".repeat(40));
    let err_depth = parse_functions_snapshot(deep.as_bytes()).unwrap_err();
    assert!(matches!(err_depth, FunctionDiscoveryError::Parse(msg) if msg.contains("depth")));

    let u64_overflow = r#"{
        "functions": [
            {
                "name": "overflow-fn",
                "tenant_id": 18446744073709551616,
                "revision": 1,
                "current": true,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let err_overflow = parse_functions_snapshot(u64_overflow.as_bytes()).unwrap_err();
    assert!(matches!(err_overflow, FunctionDiscoveryError::Parse(msg) if msg.contains("u64")));

    let negative_int = r#"{
        "functions": [
            {
                "name": "neg-fn",
                "tenant_id": -1,
                "revision": 1,
                "current": true,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let err_neg = parse_functions_snapshot(negative_int.as_bytes()).unwrap_err();
    assert!(matches!(err_neg, FunctionDiscoveryError::Parse(msg) if msg.contains("u64")));
}

#[test]
fn rejects_strict_http_header_violations_and_oversized_chunked_trailers() {
    let cl_and_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Length: 16\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );
    let plus_cl = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Length: +10\r\n",
        "\r\n",
        "0123456789"
    );
    let dup_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );
    let gzip_chunked_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Transfer-Encoding: gzip, chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );

    // 1024 trailer lines of 80 bytes each (> 64 KiB cumulative cap) while each single line is tiny.
    let mut oversized_trailers = String::from(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{\"functions\":[]}\r\n0\r\n",
    );
    let one_trailer = format!("X-Pad: {}\r\n", "a".repeat(71));
    for _ in 0..1024 {
        oversized_trailers.push_str(&one_trailer);
    }
    oversized_trailers.push_str("\r\n");

    let server = MockApiServer::start(vec![
        MockAction::Raw(cl_and_te.as_bytes().to_vec()),
        MockAction::Raw(plus_cl.as_bytes().to_vec()),
        MockAction::Raw(dup_te.as_bytes().to_vec()),
        MockAction::Raw(gzip_chunked_te.as_bytes().to_vec()),
        MockAction::Raw(oversized_trailers.into_bytes()),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let err_conflict = client.fetch().unwrap_err();
    assert!(matches!(
        err_conflict,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("both Transfer-Encoding and Content-Length")
    ));

    let err_plus_cl = client.fetch().unwrap_err();
    assert!(matches!(
        err_plus_cl,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("Content-Length")
    ));

    let err_dup_te = client.fetch().unwrap_err();
    assert!(matches!(
        err_dup_te,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("duplicate Transfer-Encoding")
    ));

    let err_gzip_te = client.fetch().unwrap_err();
    assert!(matches!(
        err_gzip_te,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("unsupported Transfer-Encoding")
    ));

    let err_trailers = client.fetch().unwrap_err();
    assert!(matches!(
        err_trailers,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("trailers exceeded")
    ));
}

#[test]
fn autoscaler_error_conversion_maps_invalid_pool_config_to_invalid_input_with_pool_id() {
    let err = FunctionDiscoveryError::InvalidPoolConfig {
        pool_id: "fn:7:resize:r1".to_owned(),
        message: "min_replicas must be <= max_replicas".to_owned(),
    };
    let converted = AutoscalerError::from(err);
    assert!(matches!(
        converted,
        AutoscalerError::InvalidInput(msg)
            if msg.contains("fn:7:resize:r1") && msg.contains("min_replicas must be <= max_replicas")
    ));
}

#[test]
fn multiple_revisions_produce_distinct_pools_and_track_rollbacks_and_retirement() {
    let single_rev = fn_json("single-fn", 7, 5001, 1, "spot", "rvisor", 2, 1, 8, 0);
    let rev1_draining = r#"{
        "name": "infer",
        "tenant_id": 7,
        "revision": 1,
        "current": false,
        "image": "registry.local/infer:v1",
        "queue_object_id": 6001,
        "shape_class": 2,
        "cpu_millis": 1000,
        "memory_mib": 512,
        "tier": "spot",
        "runtime": "rvisor",
        "target_concurrency": 2,
        "max_concurrency": 4,
        "min_replicas": 0,
        "max_replicas": 8,
        "buffer_replicas": 0,
        "scaleup_window_ms": 0,
        "scaledown_window_ms": 60000,
        "stale_after_ms": 30000,
        "created_at_unix_ms": 1700000000000,
        "updated_at_unix_ms": 1700000000500
    }"#;
    let rev2_current = r#"{
        "name": "infer",
        "tenant_id": 7,
        "revision": 2,
        "current": true,
        "image": "registry.local/infer:v2",
        "queue_object_id": 6002,
        "shape_class": 2,
        "cpu_millis": 1000,
        "memory_mib": 512,
        "tier": "spot",
        "runtime": "rvisor",
        "target_concurrency": 2,
        "max_concurrency": 4,
        "min_replicas": 1,
        "max_replicas": 8,
        "buffer_replicas": 1,
        "scaleup_window_ms": 0,
        "scaledown_window_ms": 60000,
        "stale_after_ms": 30000,
        "created_at_unix_ms": 1700000000000,
        "updated_at_unix_ms": 1700000001000
    }"#;

    let body = format!(r#"{{"functions": [{single_rev}, {rev2_current}, {rev1_draining}]}}"#);
    // Rollback: rev 1 becomes current with min/buffer=1, rev 2 drains with min/buffer=0.
    let rev1_current = rev1_draining
        .replace(r#""current": false"#, r#""current": true"#)
        .replace(r#""min_replicas": 0"#, r#""min_replicas": 1"#)
        .replace(r#""buffer_replicas": 0"#, r#""buffer_replicas": 1"#);
    let rev2_draining = rev2_current
        .replace(r#""current": true"#, r#""current": false"#)
        .replace(r#""min_replicas": 1"#, r#""min_replicas": 0"#)
        .replace(r#""buffer_replicas": 1"#, r#""buffer_replicas": 0"#);
    let body_after_rollback =
        format!(r#"{{"functions": [{single_rev}, {rev1_current}, {rev2_draining}]}}"#);
    // Retire: rev 2 disappears from snapshot.
    let body_after_retire = format!(r#"{{"functions": [{single_rev}, {rev1_current}]}}"#);

    let server = MockApiServer::start(vec![
        http_ok_content_length(&body),
        http_ok_content_length(&body_after_rollback),
        http_ok_content_length(&body_after_retire),
    ]);
    let mut client =
        FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid config");
    let mut autoscaler = PoolAutoscaler::new();

    let report = client.reconcile(&mut autoscaler).expect("reconcile");
    assert_eq!(
        report,
        FunctionSyncReport {
            discovered: 3,
            added: 3,
            updated: 0,
            unchanged: 0,
            removed: 0,
        }
    );

    let single_id = function_pool_id(7, "single-fn", 1);
    let rev1_id = function_pool_id(7, "infer", 1);
    let rev2_id = function_pool_id(7, "infer", 2);
    assert_eq!(rev1_id, "fn:7:infer:r1");
    assert_eq!(rev2_id, "fn:7:infer:r2");

    let bindings = client.queue_bindings();
    assert_eq!(bindings.len(), 3);

    assert_eq!(bindings[&single_id].queue_object_id, 5001);
    assert_eq!(bindings[&single_id].function.revision, 1);
    assert!(bindings[&single_id].function.current);

    // Two revisions of `infer` yield two distinct pools and two queue bindings.
    assert_eq!(bindings[&rev1_id].queue_object_id, 6001);
    assert_eq!(bindings[&rev1_id].function.revision, 1);
    assert!(!bindings[&rev1_id].function.current);
    assert_eq!(bindings[&rev1_id].function.min_replicas, 0);
    assert_eq!(bindings[&rev1_id].function.buffer_replicas, 0);

    assert_eq!(bindings[&rev2_id].queue_object_id, 6002);
    assert_eq!(bindings[&rev2_id].function.revision, 2);
    assert!(bindings[&rev2_id].function.current);
    assert_eq!(bindings[&rev2_id].function.min_replicas, 1);
    assert_eq!(bindings[&rev2_id].function.buffer_replicas, 1);

    // Both pools scale independently in PoolAutoscaler (rev 1 drains to 0 when idle).
    let now = Instant::now();
    let mut fleet = FleetSignals::new(0);
    let signals = BTreeMap::from([
        (rev1_id.clone(), fn_signal(0, 0, now)),
        (rev2_id.clone(), fn_signal(4, 0, now)),
    ]);
    let decisions = autoscaler.tick(now, &signals, &mut fleet);
    assert_eq!(decisions[&rev1_id].desired_replicas, 0);
    assert_eq!(decisions[&rev2_id].desired_replicas, 3); // ceil(4/2) + 1 buffer

    // Reconcile after rollback updates current, min_replicas, and buffer_replicas on both pools.
    let rb_report = client
        .reconcile(&mut autoscaler)
        .expect("reconcile rollback");
    assert_eq!(
        rb_report,
        FunctionSyncReport {
            discovered: 3,
            added: 0,
            updated: 2,
            unchanged: 1,
            removed: 0,
        }
    );
    let bindings = client.queue_bindings();
    assert!(bindings[&rev1_id].function.current);
    assert_eq!(bindings[&rev1_id].function.min_replicas, 1);
    assert_eq!(bindings[&rev1_id].function.buffer_replicas, 1);
    assert!(!bindings[&rev2_id].function.current);
    assert_eq!(bindings[&rev2_id].function.min_replicas, 0);
    assert_eq!(bindings[&rev2_id].function.buffer_replicas, 0);

    let t2 = now + Duration::from_secs(1);
    let mut fleet2 = FleetSignals::new(0);
    let signals2 = BTreeMap::from([
        (rev1_id.clone(), fn_signal(0, 0, t2)),
        (rev2_id.clone(), fn_signal(4, 0, t2)),
    ]);
    let decisions2 = autoscaler.tick(t2, &signals2, &mut fleet2);
    assert_eq!(decisions2[&rev1_id].desired_replicas, 1); // min_replicas=1
    assert_eq!(decisions2[&rev2_id].desired_replicas, 2); // ceil(4/2) + 0 buffer

    // Reconcile after rev 2 disappears removes its pool and queue binding.
    let retire_report = client.reconcile(&mut autoscaler).expect("reconcile retire");
    assert_eq!(
        retire_report,
        FunctionSyncReport {
            discovered: 2,
            added: 0,
            updated: 0,
            unchanged: 2,
            removed: 1,
        }
    );
    let bindings = client.queue_bindings();
    assert_eq!(bindings.len(), 2);
    assert!(bindings.contains_key(&single_id));
    assert!(bindings.contains_key(&rev1_id));
    assert!(!bindings.contains_key(&rev2_id));

    let t3 = t2 + Duration::from_secs(1);
    let mut fleet3 = FleetSignals::new(0);
    let signals3 = BTreeMap::from([
        (rev1_id.clone(), fn_signal(0, 0, t3)),
        (rev2_id.clone(), fn_signal(4, 0, t3)),
    ]);
    let decisions3 = autoscaler.tick(t3, &signals3, &mut fleet3);
    assert!(decisions3.contains_key(&rev1_id));
    assert!(!decisions3.contains_key(&rev2_id));

    // Duplicate same (tenant_id, name, revision) is still rejected; revision 0 is rejected.
    let dup_same_rev = format!(r#"{{"functions": [{rev2_current}, {rev2_current}]}}"#);
    assert!(matches!(
        parse_functions_snapshot(dup_same_rev.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("duplicate pool_id")
    ));
    let rev_zero = rev2_current.replace(r#""revision": 2"#, r#""revision": 0"#);
    let zero_body = format!(r#"{{"functions": [{rev_zero}]}}"#);
    assert!(matches!(
        parse_functions_snapshot(zero_body.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("revision")
    ));
}

#[test]
fn rejects_missing_or_null_revision_and_current() {
    let valid = fn_json("infer", 7, 5001, 1, "spot", "rvisor", 2, 1, 8, 0);

    let missing_revision = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""revision": 1,"#, "")
    );
    assert!(matches!(
        parse_functions_snapshot(missing_revision.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg))
            if msg.contains("revision") && msg.contains("required")
    ));

    let null_revision = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""revision": 1"#, r#""revision": null"#)
    );
    assert!(matches!(
        parse_functions_snapshot(null_revision.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("revision")
    ));

    let missing_current = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""current": true,"#, "")
    );
    assert!(matches!(
        parse_functions_snapshot(missing_current.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg))
            if msg.contains("current") && msg.contains("required")
    ));

    let null_current = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""current": true"#, r#""current": null"#)
    );
    assert!(matches!(
        parse_functions_snapshot(null_current.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("current")
    ));

    let missing_max_conc = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""max_concurrency": 2,"#, "")
    );
    assert!(matches!(
        parse_functions_snapshot(missing_max_conc.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg))
            if msg.contains("max_concurrency") && msg.contains("required")
    ));

    let null_max_conc = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""max_concurrency": 2"#, r#""max_concurrency": null"#)
    );
    assert!(matches!(
        parse_functions_snapshot(null_max_conc.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("max_concurrency")
    ));

    let low_max_conc = format!(
        r#"{{"functions": [{}]}}"#,
        valid.replace(r#""max_concurrency": 2"#, r#""max_concurrency": 1"#)
    );
    assert!(matches!(
        parse_functions_snapshot(low_max_conc.as_bytes()),
        Err(FunctionDiscoveryError::Parse(msg)) if msg.contains("max_concurrency")
    ));
}
