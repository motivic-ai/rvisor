#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for Issue #1375:
//! 1. Non-blocking `POST /v1/internal/ingress/wakeup` (`"wait": false`) and idempotent demand.
//! 2. Per-service `hold_timeout_ms` and `max_held` settings in `IngressTarget::ReplicaPool`.
//! 3. Directory version long-poll `GET /v1/internal/ingress/version`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, IngressDirectory, IngressWakeupError, IngressWakeupHandler,
    IngressWakeupRequest, IngressWakeupResult, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{Attempt, JobId, LeaderTerm, PlacementEpoch, PlacementRecord};

const ADMIN_KEY: &str = "wake-version-admin-key-01";
const TENANT_ID: u64 = 10;

struct Resp {
    status: u16,
    headers: String,
    body: String,
}

fn connect_and_send_req(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(read_timeout)).unwrap();
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    s
}

fn read_http_resp(mut s: TcpStream) -> Resp {
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("http response");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    Resp {
        status,
        headers: head.to_owned(),
        body: resp_body.to_owned(),
    }
}

fn http_req_timeout(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
) -> Resp {
    let s = connect_and_send_req(addr, token, method, path, body, read_timeout);
    read_http_resp(s)
}

fn wait_for_parked_waiters(api: &ApiServer, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let cur = api.parked_version_waiters();
        if cur == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {expected} parked version waiters (last observed {cur})"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_wake_demand(api: &ApiServer, service_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if api.wake_demand(service_id).is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for wake demand to be recorded for `{service_id}`"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn http_req(addr: SocketAddr, token: Option<&str>, method: &str, path: &str, body: &str) -> Resp {
    http_req_timeout(addr, token, method, path, body, Duration::from_secs(5))
}

fn json_u64(body: &str, key: &str) -> Option<u64> {
    let needle = format!(r#""{key}":"#);
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

fn start_api(wakeup: Option<Arc<dyn IngressWakeupHandler>>) -> (ApiServer, String) {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_ID,
            "tenant-wake",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let tenant_key = tenants
        .issue_api_key(TENANT_ID, "k1")
        .unwrap()
        .plaintext_key;

    let mut cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants)
    .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap());
    if let Some(h) = wakeup {
        cfg = cfg.with_ingress_wakeup_handler(h);
    }
    let srv = ApiServer::start(cfg).expect("start api");
    (srv, tenant_key)
}

#[derive(Default)]
struct RecordingScaleHandler {
    scaled: Mutex<Vec<(String, u32, u32, u64)>>,
}

impl RecordingScaleHandler {
    fn take_scaled(&self) -> Vec<(String, u32, u32, u64)> {
        std::mem::take(&mut *self.scaled.lock().unwrap())
    }
}

impl IngressWakeupHandler for RecordingScaleHandler {
    fn wakeup_service(
        &self,
        request: &IngressWakeupRequest,
        ingress: &IngressDirectory,
    ) -> Result<IngressWakeupResult, IngressWakeupError> {
        Err(IngressWakeupError::Timeout {
            service_id: request.service_id.clone(),
            directory_version: ingress.directory_version(),
            retry_after_secs: Some(1),
        })
    }

    fn scale_service(
        &self,
        request: &IngressWakeupRequest,
        desired: u32,
        delta: u32,
        ingress: &IngressDirectory,
    ) -> Result<u64, IngressWakeupError> {
        self.scaled.lock().unwrap().push((
            request.service_id.clone(),
            desired,
            delta,
            request.queued,
        ));
        Ok(ingress.directory_version())
    }
}

#[test]
fn non_blocking_wakeup_records_idempotent_bounded_demand_and_preserves_blocking() {
    // 1. Default handler: non-blocking returns 202 immediately with directory_version and
    //    records the exact same demand as the blocking path.
    let (api, _tenant_key) = start_api(None);
    let addr = api.local_addr();

    // Create a function pool for `svc-cold` with target_concurrency=2 and max_replicas=4.
    let fn_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/functions",
        r#"{"name":"svc-cold","tenant_id":10,"image":"app:v1","queue_object_id":1,"target_concurrency":2,"min_replicas":0,"max_replicas":4}"#,
    );
    assert_eq!(fn_resp.status, 201, "body={}", fn_resp.body);

    // Register cold replica-pool ingress route (0 replicas, scale_from_zero=true).
    let route_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"cold.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-cold","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(route_resp.status, 201, "body={}", route_resp.body);
    let ver = json_u64(&route_resp.body, "directory_version").unwrap();

    // Also register a second cold service to compare blocking vs non-blocking demand recording.
    let route_block = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"cold-blk.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-blk","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(route_block.status, 201, "body={}", route_block.body);
    let ver = json_u64(&route_block.body, "directory_version")
        .unwrap()
        .max(ver);

    // Blocking path (no `wait` field) records demand and times out with 504 as before.
    let blk = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-blk","queued":3,"timeout_ms":40}"#,
    );
    assert_eq!(blk.status, 504, "body={}", blk.body);

    // Non-blocking wake (`"wait": false`) returns 202 immediately (well under timeout_ms=10000).
    let t0 = Instant::now();
    let nb1 = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-cold","queued":3,"timeout_ms":10000,"wait":false}"#,
    );
    let elapsed = t0.elapsed();
    assert_eq!(nb1.status, 202, "body={}", nb1.body);
    assert!(
        elapsed < Duration::from_secs(1),
        "non-blocking wake blocked for {elapsed:?}"
    );
    assert_eq!(json_u64(&nb1.body, "directory_version"), Some(ver));
    assert!(!nb1.body.contains("endpoint"), "body={}", nb1.body);
    assert!(!nb1.body.contains("job_id"), "body={}", nb1.body);
    assert!(!nb1.body.contains("ready"), "body={}", nb1.body);

    // ceil(3 / 2) = 2 replicas desired and starting.
    let d1 = api.wake_demand("svc-cold").expect("demand recorded");
    assert_eq!(d1.desired_replicas, 2);
    assert_eq!(d1.starting_replicas, 2);
    assert_eq!(d1.peak_queued, 3);

    // Blocking path with the same queued=3 on a service with the same pool config records the
    // exact same desired=2 before returning 200 once a replica becomes ready.
    let fn_blk = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/functions",
        r#"{"name":"svc-blk","tenant_id":10,"image":"app:v1","queue_object_id":2,"target_concurrency":2,"min_replicas":0,"max_replicas":4}"#,
    );
    assert_eq!(fn_blk.status, 201, "body={}", fn_blk.body);

    let blk_stream = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-blk","queued":3,"timeout_ms":2000,"wait":true}"#,
        Duration::from_secs(5),
    );
    let blk_handle = thread::spawn(move || read_http_resp(blk_stream));
    wait_for_wake_demand(&api, "svc-blk", Duration::from_secs(5));
    let up = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"cold-blk.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-blk","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-000g000000000009","endpoint":"127.0.0.1:19001","state":"ready"}]}}"#,
    );
    assert_eq!(up.status, 201, "body={}", up.body);
    let blk_ok = blk_handle.join().unwrap();
    assert_eq!(blk_ok.status, 200, "body={}", blk_ok.body);
    assert!(
        blk_ok.body.contains(r#""ready":true"#),
        "body={}",
        blk_ok.body
    );
    assert!(
        blk_ok.body.contains(r#""endpoint":"127.0.0.1:19001""#),
        "body={}",
        blk_ok.body
    );
    let d_blk = api
        .wake_demand("svc-blk")
        .expect("blocking demand recorded");
    assert_eq!(d_blk.desired_replicas, d1.desired_replicas);

    // Invalid `"wait"` values -> 400 Bad Request.
    for bad_body in [
        r#"{"service_id":"svc-cold","wait":"no"}"#,
        r#"{"service_id":"svc-cold","wait":0}"#,
        r#"{"service_id":"svc-cold","wait":null}"#,
        r#"{"service_id":"svc-cold","queued":"bad","wait":false}"#,
        r#"{"service_id":"svc-cold","in_flight":-1,"wait":false}"#,
    ] {
        let bad = http_req(
            addr,
            Some(ADMIN_KEY),
            "POST",
            "/v1/internal/ingress/wakeup",
            bad_body,
        );
        assert_eq!(bad.status, 400, "req={bad_body} resp={}", bad.body);
    }

    drop(api);

    // 2. Custom scale handler verifies idempotent demand, delta calculation, max_replicas cap,
    //    ready-capacity no-op, and expired-timeout no-op.
    let recorder = Arc::new(RecordingScaleHandler::default());
    let (api2, _) = start_api(Some(Arc::clone(&recorder) as Arc<dyn IngressWakeupHandler>));
    let addr2 = api2.local_addr();

    let fn2 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/functions",
        r#"{"name":"svc-scale","tenant_id":10,"image":"app:v1","queue_object_id":3,"target_concurrency":2,"min_replicas":0,"max_replicas":4}"#,
    );
    assert_eq!(fn2.status, 201, "body={}", fn2.body);
    let r2 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"scale.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-scale","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(r2.status, 201, "body={}", r2.body);

    // timeout_ms=0 (demand timeout already passed) -> 202, changes nothing.
    let expired = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":4,"timeout_ms":0,"wait":false}"#,
    );
    assert_eq!(expired.status, 202, "body={}", expired.body);
    assert!(recorder.take_scaled().is_empty());
    assert!(api2.wake_demand("svc-scale").is_none());

    // queued=3, target=2 -> ceil(3/2)=2, delta=2.
    let p1 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":3,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p1.status, 202, "body={}", p1.body);
    assert_eq!(
        recorder.take_scaled(),
        vec![("svc-scale".to_owned(), 2, 2, 3)]
    );

    // Repeat with same queued=3 -> starts nothing more.
    let p2 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":3,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p2.status, 202, "body={}", p2.body);
    assert!(recorder.take_scaled().is_empty());

    // Repeat with smaller queued=1 -> starts nothing more.
    let p3 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":1,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p3.status, 202, "body={}", p3.body);
    assert!(recorder.take_scaled().is_empty());

    // Larger queued=5 -> ceil(5/2)=3, starting=2 already counted -> delta=1!
    let p4 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":5,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p4.status, 202, "body={}", p4.body);
    assert_eq!(
        recorder.take_scaled(),
        vec![("svc-scale".to_owned(), 3, 1, 5)]
    );

    // Huge queued=100 -> clamped to max_replicas=4, delta=1 (4 - 3).
    let p5 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":100,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p5.status, 202, "body={}", p5.body);
    assert_eq!(
        recorder.take_scaled(),
        vec![("svc-scale".to_owned(), 4, 1, 100)]
    );

    // Even larger queued=500 -> already at max_replicas=4, starts nothing more.
    let p6 = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-scale","queued":500,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p6.status, 202, "body={}", p6.body);
    assert!(recorder.take_scaled().is_empty());
    assert_eq!(api2.wake_demand("svc-scale").unwrap().desired_replicas, 4);

    // Service that already has ready capacity -> 202 with version and changes nothing.
    let r_warm = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"warm.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-warm","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-000g000000000001","endpoint":"127.0.0.1:18081","state":"ready"},{"job_id":"job-000g000000000002","endpoint":"127.0.0.1:18082","state":"ready"}]}}"#,
    );
    assert_eq!(r_warm.status, 201, "body={}", r_warm.body);
    let warm_ver = json_u64(&r_warm.body, "directory_version").unwrap();

    let p_warm = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-warm","queued":2,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p_warm.status, 202, "body={}", p_warm.body);
    assert_eq!(json_u64(&p_warm.body, "directory_version"), Some(warm_ver));
    assert!(recorder.take_scaled().is_empty());
    let warm_demand = api2
        .wake_demand("svc-warm")
        .expect("desired demand recorded for load report");
    assert_eq!(warm_demand.desired_replicas, 2);
    assert_eq!(warm_demand.starting_replicas, 0);

    // Service with scale_from_zero=false and 0 replicas -> 503 even with wait=false.
    let r_nosfz = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"nosfz.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-nosfz","tenant_id":10,"network_id":10,"scale_from_zero":false,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(r_nosfz.status, 201, "body={}", r_nosfz.body);
    let p_nosfz = http_req(
        addr2,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-nosfz","queued":2,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(p_nosfz.status, 503, "body={}", p_nosfz.body);
    assert!(recorder.take_scaled().is_empty());
    assert!(api2.wake_demand("svc-nosfz").is_none());
}

#[test]
fn ingress_lookup_exposes_hold_settings_when_set_omits_when_unset_and_refuses_zero() {
    let (api, _) = start_api(None);
    let addr = api.local_addr();

    // 1. Route created without hold_timeout_ms / max_held omits both fields in lookup JSON.
    let r_unset = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"unset.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-unset","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(r_unset.status, 201, "body={}", r_unset.body);
    assert!(!r_unset.body.contains("hold_timeout_ms"));
    assert!(!r_unset.body.contains("max_held"));

    let l_unset = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=unset.apps.rvisor.local",
        "",
    );
    assert_eq!(l_unset.status, 200, "body={}", l_unset.body);
    assert!(!l_unset.body.contains("hold_timeout_ms"));
    assert!(!l_unset.body.contains("max_held"));

    // 2. Route created with both hold_timeout_ms and max_held surfaces both in lookup JSON.
    let r_set = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"held.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-held","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"hold_timeout_ms":12500,"max_held":32,"replicas":[]}}"#,
    );
    assert_eq!(r_set.status, 201, "body={}", r_set.body);
    assert_eq!(json_u64(&r_set.body, "hold_timeout_ms"), Some(12_500));
    assert_eq!(json_u64(&r_set.body, "max_held"), Some(32));

    let l_set = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=held.apps.rvisor.local",
        "",
    );
    assert_eq!(l_set.status, 200, "body={}", l_set.body);
    assert_eq!(json_u64(&l_set.body, "hold_timeout_ms"), Some(12_500));
    assert_eq!(json_u64(&l_set.body, "max_held"), Some(32));

    // 3. Updating via PUT with an omitted optional field inherits it; explicit `null` clears it.
    let r_inherit = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"held.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-held","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"hold_timeout_ms":7500,"replicas":[]}}"#,
    );
    assert_eq!(r_inherit.status, 201, "body={}", r_inherit.body);
    let l_inherit = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=held.apps.rvisor.local",
        "",
    );
    assert_eq!(l_inherit.status, 200, "body={}", l_inherit.body);
    assert_eq!(json_u64(&l_inherit.body, "hold_timeout_ms"), Some(7_500));
    assert_eq!(json_u64(&l_inherit.body, "max_held"), Some(32));

    let r_one = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"held.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-held","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"hold_timeout_ms":7500,"max_held":null,"replicas":[]}}"#,
    );
    assert_eq!(r_one.status, 201, "body={}", r_one.body);
    let l_one = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=held.apps.rvisor.local",
        "",
    );
    assert_eq!(l_one.status, 200, "body={}", l_one.body);
    assert_eq!(json_u64(&l_one.body, "hold_timeout_ms"), Some(7_500));
    assert!(!l_one.body.contains("max_held"), "body={}", l_one.body);

    // 4. Zero, negative, or non-integer values are refused with 400 on both POST and PUT,
    //    leaving the existing stored route untouched.
    for method in ["POST", "PUT"] {
        for bad_target in [
            r#""hold_timeout_ms":0"#,
            r#""max_held":0"#,
            r#""hold_timeout_ms":-5"#,
            r#""max_held":-1"#,
            r#""hold_timeout_ms":"5000""#,
            r#""max_held":"16""#,
        ] {
            let body = format!(
                r#"{{"hostname":"held.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-held","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,{bad_target},"replicas":[]}}}}"#
            );
            let bad = http_req(addr, Some(ADMIN_KEY), method, "/v1/ingress/routes", &body);
            assert_eq!(
                bad.status, 400,
                "method={method} field={bad_target} resp={}",
                bad.body
            );
        }
    }

    // Stored record remains intact after rejected updates.
    let l_after = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=held.apps.rvisor.local",
        "",
    );
    assert_eq!(l_after.status, 200, "body={}", l_after.body);
    assert_eq!(json_u64(&l_after.body, "hold_timeout_ms"), Some(7_500));
    assert!(!l_after.body.contains("max_held"));
}

// ============================================================================
// 3. Directory version long-poll (`GET /v1/internal/ingress/version`)
// ============================================================================

#[test]
fn ingress_version_long_poll_auth_validation_wakeup_timeout_and_fanout() {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_ID,
            "tenant-lp",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let tenant_key = tenants
        .issue_api_key(TENANT_ID, "tenant-lp-key")
        .unwrap()
        .plaintext_key;

    let signer_token = "ingress-signer-version-token-01";
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress_signer_token(Some(signer_token.into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap());
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    // Seed one route so directory_version >= 1 and issue a scoped router token.
    let seed = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"lp.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-lp","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(seed.status, 201, "body={}", seed.body);
    let v1 = json_u64(&seed.body, "directory_version").expect("seed directory_version");
    assert!(v1 >= 1);

    let rt_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/services/svc-lp/router-tokens",
        r#"{"label":"edge-lp"}"#,
    );
    assert_eq!(rt_resp.status, 201, "body={}", rt_resp.body);
    let router_token = rt_resp
        .body
        .split(r#""token":""#)
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("router token")
        .to_owned();

    // 1. Auth checks: unauthenticated -> 401 + WWW-Authenticate; bad token -> 401;
    //    tenant key -> 403; admin, signer token, and scoped router token -> 200.
    let no_auth = http_req(
        addr,
        None,
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(no_auth.status, 401, "body={}", no_auth.body);
    assert!(
        no_auth
            .headers
            .to_ascii_lowercase()
            .contains("www-authenticate: bearer"),
        "headers={}",
        no_auth.headers
    );

    let bad_auth = http_req(
        addr,
        Some("wrong-token"),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(bad_auth.status, 401, "body={}", bad_auth.body);

    let tenant_auth = http_req(
        addr,
        Some(&tenant_key),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(tenant_auth.status, 403, "body={}", tenant_auth.body);

    for tok in [ADMIN_KEY, signer_token, router_token.as_str()] {
        let t0 = Instant::now();
        let ok = http_req(
            addr,
            Some(tok),
            "GET",
            "/v1/internal/ingress/version?after=0&timeout_ms=5000",
            "",
        );
        assert_eq!(ok.status, 200, "body={}", ok.body);
        assert_eq!(json_u64(&ok.body, "directory_version"), Some(v1));
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "already-above-after must return immediately, took {:?}",
            t0.elapsed()
        );
    }

    // 2. Validation: missing or malformed `after`/`timeout_ms` -> 400; POST -> 405.
    for bad_path in [
        "/v1/internal/ingress/version",
        "/v1/internal/ingress/version?after=0",
        "/v1/internal/ingress/version?timeout_ms=100",
        "/v1/internal/ingress/version?after=-1&timeout_ms=100",
        "/v1/internal/ingress/version?after=abc&timeout_ms=100",
        "/v1/internal/ingress/version?after=0&timeout_ms=abc",
        "/v1/internal/ingress/version?after=0&timeout_ms=-5",
        "/v1/internal/ingress/version?after=&timeout_ms=100",
    ] {
        let r = http_req(addr, Some(ADMIN_KEY), "GET", bad_path, "");
        assert_eq!(r.status, 400, "path={bad_path} body={}", r.body);
    }
    let wrong_method = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(wrong_method.status, 405, "body={}", wrong_method.body);

    // 3. Timeout with no version change returns unchanged version (<= after).
    let t_to = Instant::now();
    let timed_out = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v1}&timeout_ms=150"),
        "",
    );
    let to_elapsed = t_to.elapsed();
    assert_eq!(timed_out.status, 200, "body={}", timed_out.body);
    assert_eq!(json_u64(&timed_out.body, "directory_version"), Some(v1));
    assert!(
        to_elapsed >= Duration::from_millis(100),
        "expected wait near 150ms, elapsed={to_elapsed:?}"
    );

    // 4. Blocks and returns well before timeout when a directory change bumps the version.
    let waiter_stream = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v1}&timeout_ms=5000"),
        "",
        Duration::from_secs(10),
    );
    let waiter = thread::spawn(move || {
        let t0 = Instant::now();
        let resp = read_http_resp(waiter_stream);
        (resp, t0.elapsed())
    });
    wait_for_parked_waiters(&api, 1, Duration::from_secs(5));
    let bump = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"lp.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-lp","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:19101","state":"ready"}]}}"#,
    );
    assert_eq!(bump.status, 201, "body={}", bump.body);
    let v2 = json_u64(&bump.body, "directory_version").expect("v2");
    assert!(v2 > v1);

    let (w_resp, w_elapsed) = waiter.join().expect("waiter thread");
    assert_eq!(w_resp.status, 200, "body={}", w_resp.body);
    assert_eq!(json_u64(&w_resp.body, "directory_version"), Some(v2));
    assert!(
        w_elapsed < Duration::from_millis(2500),
        "expected wake before 5000ms timeout, elapsed={w_elapsed:?}"
    );

    // 5. Fanout: many concurrent waiters are all woken by a single bump.
    const FANOUT: usize = 8;
    let streams: Vec<_> = (0..FANOUT)
        .map(|_| {
            connect_and_send_req(
                addr,
                Some(signer_token),
                "GET",
                &format!("/v1/internal/ingress/version?after={v2}&timeout_ms=5000"),
                "",
                Duration::from_secs(10),
            )
        })
        .collect();
    let handles: Vec<_> = streams
        .into_iter()
        .map(|stream| {
            thread::spawn(move || {
                let t0 = Instant::now();
                let resp = read_http_resp(stream);
                (resp, t0.elapsed())
            })
        })
        .collect();
    wait_for_parked_waiters(&api, FANOUT, Duration::from_secs(5));
    let bump2 = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"lp.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-lp","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:19101","state":"ready"},{"job_id":"job-0000000000000002","endpoint":"127.0.0.1:19102","state":"ready"}]}}"#,
    );
    assert_eq!(bump2.status, 201, "body={}", bump2.body);
    let v3 = json_u64(&bump2.body, "directory_version").expect("v3");
    assert!(v3 > v2);

    for (idx, h) in handles.into_iter().enumerate() {
        let (resp, elapsed) = h.join().expect("fanout waiter");
        assert_eq!(resp.status, 200, "waiter {idx} body={}", resp.body);
        assert_eq!(
            json_u64(&resp.body, "directory_version"),
            Some(v3),
            "waiter {idx}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "waiter {idx} took too long: {elapsed:?}"
        );
    }
}

#[test]
fn ingress_version_long_poll_waiter_bound_and_prompt_shutdown() {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_ID,
            "tenant-bound",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_max_version_waiters(2);
    let mut api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    let v0 = api.ingress().directory_version();

    // Connect and park 2 waiters (filling the configured cap of 2) before probing.
    let s1 = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000"),
        "",
        Duration::from_secs(10),
    );
    let s2 = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000"),
        "",
        Duration::from_secs(10),
    );
    let w1 = thread::spawn(move || read_http_resp(s1));
    let w2 = thread::spawn(move || read_http_resp(s2));

    wait_for_parked_waiters(&api, 2, Duration::from_secs(5));
    assert!(
        !w1.is_finished() && !w2.is_finished(),
        "w1 and w2 should be parked"
    );

    let rejected = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000"),
        "",
    );
    assert_eq!(
        rejected.status, 503,
        "3rd concurrent waiter must receive 503 when cap=2 is full; body={}",
        rejected.body
    );
    assert!(
        rejected.body.contains("too_many_waiters"),
        "body={}",
        rejected.body
    );
    assert!(
        rejected
            .headers
            .to_ascii_lowercase()
            .contains("retry-after:"),
        "headers={}",
        rejected.headers
    );

    // Bump version so the 2 parked waiters wake and release their slots.
    let seed = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"bound.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-bound","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(seed.status, 201, "body={}", seed.body);
    let v1 = json_u64(&seed.body, "directory_version").expect("v1");
    assert!(v1 > v0);

    let r1 = w1.join().expect("w1");
    let r2 = w2.join().expect("w2");
    assert_eq!(r1.status, 200, "r1={}", r1.body);
    assert_eq!(r2.status, 200, "r2={}", r2.body);
    assert_eq!(json_u64(&r1.body, "directory_version"), Some(v1));
    assert_eq!(json_u64(&r2.body, "directory_version"), Some(v1));

    // Connect and park one waiter with a long timeout (30 s, also testing clamping with 999999),
    // wait until it is observed parked, then shut down and verify shutdown does not hang.
    let mut parked_stream = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v1}&timeout_ms=999999"),
        "",
        Duration::from_secs(5),
    );
    let parked = thread::spawn(move || {
        let mut raw = String::new();
        let _ = parked_stream.read_to_string(&mut raw);
        raw
    });
    wait_for_parked_waiters(&api, 1, Duration::from_secs(5));

    let shut_start = Instant::now();
    api.shutdown();
    let shut_elapsed = shut_start.elapsed();
    assert!(
        shut_elapsed < Duration::from_secs(2),
        "ApiServer::shutdown hung with parked version waiter: {shut_elapsed:?}"
    );

    let parked_raw = parked.join().expect("parked waiter exited");
    assert!(
        parked_raw.is_empty()
            || parked_raw.starts_with("HTTP/1.1 503 ")
            || parked_raw.starts_with("HTTP/1.1 200 "),
        "unexpected shutdown response: {parked_raw}"
    );
}

struct FailOnceScaleHandler {
    remaining_failures: AtomicUsize,
    calls: Mutex<Vec<(String, u32, u32)>>,
}

impl FailOnceScaleHandler {
    fn new(failures: usize) -> Self {
        Self {
            remaining_failures: AtomicUsize::new(failures),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, u32, u32)> {
        self.calls.lock().unwrap().clone()
    }
}

impl IngressWakeupHandler for FailOnceScaleHandler {
    fn wakeup_service(
        &self,
        request: &IngressWakeupRequest,
        ingress: &IngressDirectory,
    ) -> Result<IngressWakeupResult, IngressWakeupError> {
        Err(IngressWakeupError::Timeout {
            service_id: request.service_id.clone(),
            directory_version: ingress.directory_version(),
            retry_after_secs: Some(1),
        })
    }

    fn scale_service(
        &self,
        request: &IngressWakeupRequest,
        desired: u32,
        delta: u32,
        ingress: &IngressDirectory,
    ) -> Result<u64, IngressWakeupError> {
        self.calls
            .lock()
            .unwrap()
            .push((request.service_id.clone(), desired, delta));
        let prev = self
            .remaining_failures
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        if prev.is_ok() {
            return Err(IngressWakeupError::Unavailable {
                message: "scheduler temporarily unavailable".to_owned(),
                directory_version: ingress.directory_version(),
                retry_after_secs: Some(1),
            });
        }
        Ok(ingress.directory_version())
    }
}

#[test]
fn failed_scale_service_rolls_back_demand_so_retry_scales_again() {
    let handler = Arc::new(FailOnceScaleHandler::new(1));
    let (api, _) = start_api(Some(Arc::clone(&handler) as Arc<dyn IngressWakeupHandler>));
    let addr = api.local_addr();

    let fn_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/functions",
        r#"{"name":"svc-retry","tenant_id":10,"image":"app:v1","queue_object_id":10,"target_concurrency":2,"min_replicas":0,"max_replicas":4}"#,
    );
    assert_eq!(fn_resp.status, 201, "body={}", fn_resp.body);

    let route_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"retry.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-retry","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(route_resp.status, 201, "body={}", route_resp.body);
    let ver = json_u64(&route_resp.body, "directory_version").unwrap();

    // First post fails in scale_service -> 503 and demand is rolled back.
    let first = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-retry","queued":3,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(first.status, 503, "body={}", first.body);
    assert!(
        api.wake_demand("svc-retry").is_none(),
        "failed scale_service must remove newly created demand entry"
    );

    // Retry with identical body calls scale_service again with desired=2, delta=2 and gets 202.
    let second = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-retry","queued":3,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(second.status, 202, "body={}", second.body);
    assert_eq!(json_u64(&second.body, "directory_version"), Some(ver));
    assert_eq!(
        handler.calls(),
        vec![
            ("svc-retry".to_owned(), 2, 2),
            ("svc-retry".to_owned(), 2, 2),
        ]
    );
    let recorded = api
        .wake_demand("svc-retry")
        .expect("demand recorded after retry");
    assert_eq!(recorded.desired_replicas, 2);
    assert_eq!(recorded.starting_replicas, 2);
}

#[test]
fn version_long_poll_returns_503_immediately_when_max_connections_is_one() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_max_connections(1);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let v0 = api.ingress().directory_version();

    let t0 = Instant::now();
    let resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000"),
        "",
    );
    assert_eq!(resp.status, 503, "body={}", resp.body);
    assert!(resp.body.contains("too_many_waiters"), "body={}", resp.body);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "expected immediate 503 when version_waiters=0, elapsed={:?}",
        t0.elapsed()
    );
}

#[test]
fn scoped_router_token_non_blocking_wakeup_allows_own_service_and_refuses_other() {
    let recorder = Arc::new(RecordingScaleHandler::default());
    let (api, _) = start_api(Some(Arc::clone(&recorder) as Arc<dyn IngressWakeupHandler>));
    let addr = api.local_addr();

    for (svc, host) in [
        ("svc-alpha", "alpha.apps.rvisor.local"),
        ("svc-beta", "beta.apps.rvisor.local"),
    ] {
        let route = http_req(
            addr,
            Some(ADMIN_KEY),
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"hostname":"{host}","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"{svc}","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}}}"#
            ),
        );
        assert_eq!(route.status, 201, "svc={svc} body={}", route.body);
    }

    let rt_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/services/svc-alpha/router-tokens",
        r#"{"label":"edge-alpha"}"#,
    );
    assert_eq!(rt_resp.status, 201, "body={}", rt_resp.body);
    let alpha_token = rt_resp
        .body
        .split(r#""token":""#)
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("router token")
        .to_owned();

    // Posting wait=false for the token's own service succeeds with 202 and triggers scaling.
    let own = http_req(
        addr,
        Some(&alpha_token),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-alpha","queued":2,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(own.status, 202, "body={}", own.body);
    assert_eq!(
        recorder.take_scaled(),
        vec![("svc-alpha".to_owned(), 2, 2, 2)]
    );

    // Posting wait=false for another service is refused with 403 and starts nothing.
    let other = http_req(
        addr,
        Some(&alpha_token),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-beta","queued":2,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(other.status, 403, "body={}", other.body);
    assert!(recorder.take_scaled().is_empty());
    assert!(api.wake_demand("svc-beta").is_none());
}

// ============================================================================
// 4. Directory epoch across internal ingress responses and version long-poll
// ============================================================================

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":"#);
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn assert_is_16_lower_hex(val: &str) {
    assert_eq!(
        val.len(),
        16,
        "directory_epoch must be 16 hex digits, got `{val}`"
    );
    assert!(
        val.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "directory_epoch must be lower-case hex, got `{val}`"
    );
}

#[test]
fn directory_epoch_present_and_consistent_across_internal_ingress_responses() {
    let (api, _tenant_key) = start_api(None);
    let addr = api.local_addr();

    // Public route creation stays unchanged (no directory_epoch).
    let route_resp = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"epoch.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-epoch","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(route_resp.status, 201, "body={}", route_resp.body);
    assert!(
        !route_resp.body.contains("directory_epoch"),
        "public route response must not carry directory_epoch: {}",
        route_resp.body
    );

    // 1. Lookup answer (200).
    let lookup_ok = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=epoch.apps.rvisor.local",
        "",
    );
    assert_eq!(lookup_ok.status, 200, "body={}", lookup_ok.body);
    let epoch = json_str(&lookup_ok.body, "directory_epoch").expect("lookup directory_epoch");
    assert_is_16_lower_hex(&epoch);
    assert_eq!(epoch, api.ingress().directory_epoch_hex());

    // 2. Lookup error envelopes (404 not_found and 400 invalid_hostname).
    let lookup_404 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=missing.apps.rvisor.local",
        "",
    );
    assert_eq!(lookup_404.status, 404, "body={}", lookup_404.body);
    assert_eq!(
        json_str(&lookup_404.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );

    let lookup_400 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=invalid..host",
        "",
    );
    assert_eq!(lookup_400.status, 400, "body={}", lookup_400.body);
    assert_eq!(
        json_str(&lookup_400.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );

    // The edge's ACME lookup (404; the 200 answer is asserted in `m5_api_integration.rs`).
    let acme_404 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/acme/missing.apps.rvisor.local/no-such-token",
        "",
    );
    assert_eq!(acme_404.status, 404, "body={}", acme_404.body);
    assert_eq!(
        json_str(&acme_404.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );

    // 3. Non-blocking wake 202.
    let wake_202 = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-epoch","queued":1,"timeout_ms":5000,"wait":false}"#,
    );
    assert_eq!(wake_202.status, 202, "body={}", wake_202.body);
    assert_eq!(
        json_str(&wake_202.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );

    // 4. Version answer (200).
    let ver_1 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(ver_1.status, 200, "body={}", ver_1.body);
    assert_eq!(
        json_str(&ver_1.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );
    let v1 = json_u64(&ver_1.body, "directory_version").expect("v1");

    // Service-auth snapshot (200) and error (404) also carry the same epoch.
    let sa_ok = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/service-auth?service_id=svc-epoch",
        "",
    );
    assert_eq!(sa_ok.status, 200, "body={}", sa_ok.body);
    assert_eq!(
        json_str(&sa_ok.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );
    let sa_404 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/service-auth?service_id=no-such-svc",
        "",
    );
    assert_eq!(sa_404.status, 404, "body={}", sa_404.body);
    assert_eq!(
        json_str(&sa_404.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );

    // Epoch stays unchanged across a version bump on the same server.
    let bump = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"epoch.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-epoch","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:19201","state":"ready"}]}}"#,
    );
    assert_eq!(bump.status, 201, "body={}", bump.body);

    let ver_2 = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(ver_2.status, 200, "body={}", ver_2.body);
    assert!(json_u64(&ver_2.body, "directory_version").unwrap() > v1);
    assert_eq!(
        json_str(&ver_2.body, "directory_epoch").as_deref(),
        Some(epoch.as_str())
    );
}

#[test]
fn two_servers_have_distinct_epochs_random_and_fixed() {
    // Random epochs from default OS-backed constructor differ across two servers.
    let (srv_a, _) = start_api(None);
    let (srv_b, _) = start_api(None);

    let resp_a = http_req(
        srv_a.local_addr(),
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    let resp_b = http_req(
        srv_b.local_addr(),
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(resp_a.status, 200, "body={}", resp_a.body);
    assert_eq!(resp_b.status, 200, "body={}", resp_b.body);
    let epoch_a = json_str(&resp_a.body, "directory_epoch").expect("epoch_a");
    let epoch_b = json_str(&resp_b.body, "directory_epoch").expect("epoch_b");
    assert_is_16_lower_hex(&epoch_a);
    assert_is_16_lower_hex(&epoch_b);
    assert_ne!(epoch_a, epoch_b, "random epochs should differ");

    // Fixed epochs via `IngressDirectory::with_epoch` are echoed zero-padded.
    let start_fixed = |epoch: u64| {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some(ADMIN_KEY.into()))
            .with_ingress(IngressDirectory::with_epoch("apps.rvisor.local", epoch).unwrap());
        ApiServer::start(cfg).expect("start api")
    };
    let fixed_1 = start_fixed(0x0000_0000_0000_002a);
    let fixed_2 = start_fixed(0xdead_beef_cafe_babe);

    let r1 = http_req(
        fixed_1.local_addr(),
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    let r2 = http_req(
        fixed_2.local_addr(),
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/ingress/version?after=0&timeout_ms=100",
        "",
    );
    assert_eq!(r1.status, 200, "body={}", r1.body);
    assert_eq!(r2.status, 200, "body={}", r2.body);
    assert_eq!(
        json_str(&r1.body, "directory_epoch").as_deref(),
        Some("000000000000002a")
    );
    assert_eq!(
        json_str(&r2.body, "directory_epoch").as_deref(),
        Some("deadbeefcafebabe")
    );
}

#[test]
fn version_long_poll_epoch_matching_parks_mismatched_returns_immediately_and_malformed_400() {
    let fixed_epoch = 0x0123_4567_89ab_cdef;
    let fixed_hex = "0123456789abcdef";
    let other_hex = "fedcba9876543210";

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress(IngressDirectory::with_epoch("apps.rvisor.local", fixed_epoch).unwrap());
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let v0 = api.ingress().directory_version();

    // 1. Matching epoch with after == current version parks until timeout.
    let t_match = Instant::now();
    let matched = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=150&epoch={fixed_hex}"),
        "",
    );
    let match_elapsed = t_match.elapsed();
    assert_eq!(matched.status, 200, "body={}", matched.body);
    assert_eq!(json_u64(&matched.body, "directory_version"), Some(v0));
    assert_eq!(
        json_str(&matched.body, "directory_epoch").as_deref(),
        Some(fixed_hex)
    );
    assert!(
        match_elapsed >= Duration::from_millis(100),
        "matching epoch should park until timeout, elapsed={match_elapsed:?}"
    );

    // 2. Different epoch with after == current version (and after > current version) returns
    //    immediately with the server's epoch and current version.
    for after in [v0, v0 + 1000] {
        let t_diff = Instant::now();
        let diff = http_req(
            addr,
            Some(ADMIN_KEY),
            "GET",
            &format!(
                "/v1/internal/ingress/version?after={after}&timeout_ms=5000&epoch={other_hex}"
            ),
            "",
        );
        let diff_elapsed = t_diff.elapsed();
        assert_eq!(diff.status, 200, "after={after} body={}", diff.body);
        assert_eq!(json_u64(&diff.body, "directory_version"), Some(v0));
        assert_eq!(
            json_str(&diff.body, "directory_epoch").as_deref(),
            Some(fixed_hex)
        );
        assert!(
            diff_elapsed < Duration::from_secs(2),
            "mismatched epoch must return immediately, after={after} elapsed={diff_elapsed:?}"
        );
    }

    // 3. Malformed epoch (wrong length, upper-case, non-hex) answers 400 invalid_request.
    for bad_epoch in [
        "",
        "0123456789abcde",
        "0123456789abcdef0",
        "0123456789ABCDEF",
        "0123456789abcdeF",
        "0123456789abcdeg",
        "0x23456789abcdef",
        "+123456789abcdef",
        "-123456789abcdef",
    ] {
        let resp = http_req(
            addr,
            Some(ADMIN_KEY),
            "GET",
            &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=100&epoch={bad_epoch}"),
            "",
        );
        assert_eq!(
            resp.status, 400,
            "bad_epoch=`{bad_epoch}` body={}",
            resp.body
        );
        assert_eq!(
            json_str(&resp.body, "error").as_deref(),
            Some("invalid_request"),
            "bad_epoch=`{bad_epoch}` body={}",
            resp.body
        );
        assert_eq!(
            json_str(&resp.body, "directory_epoch").as_deref(),
            Some(fixed_hex),
            "bad_epoch=`{bad_epoch}` body={}",
            resp.body
        );
    }
}

#[test]
fn version_long_poll_mismatched_epoch_succeeds_when_waiter_limit_exhausted() {
    let fixed_epoch = 0x1111_2222_3333_4444;
    let fixed_hex = "1111222233334444";
    let other_hex = "5555666677778888";

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_ID,
            "tenant-epoch-cap",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::with_epoch("apps.rvisor.local", fixed_epoch).unwrap())
        .with_max_version_waiters(2);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let v0 = api.ingress().directory_version();

    // Exhaust the 2 waiter slots with matching-epoch parked long-polls.
    let s1 = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000&epoch={fixed_hex}"),
        "",
        Duration::from_secs(10),
    );
    let s2 = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000&epoch={fixed_hex}"),
        "",
        Duration::from_secs(10),
    );
    let w1 = thread::spawn(move || read_http_resp(s1));
    let w2 = thread::spawn(move || read_http_resp(s2));
    wait_for_parked_waiters(&api, 2, Duration::from_secs(5));

    // Confirm a matching-epoch waiter is rejected with 503 too_many_waiters (carrying epoch).
    let rejected = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000&epoch={fixed_hex}"),
        "",
    );
    assert_eq!(rejected.status, 503, "body={}", rejected.body);
    assert_eq!(
        json_str(&rejected.body, "error").as_deref(),
        Some("too_many_waiters")
    );
    assert_eq!(
        json_str(&rejected.body, "directory_epoch").as_deref(),
        Some(fixed_hex)
    );

    // Mismatched-epoch request answers 200 immediately without consuming a waiter slot.
    let t0 = Instant::now();
    let mismatch = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/internal/ingress/version?after={v0}&timeout_ms=5000&epoch={other_hex}"),
        "",
    );
    assert_eq!(mismatch.status, 200, "body={}", mismatch.body);
    assert_eq!(json_u64(&mismatch.body, "directory_version"), Some(v0));
    assert_eq!(
        json_str(&mismatch.body, "directory_epoch").as_deref(),
        Some(fixed_hex)
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "mismatched epoch under exhausted waiters must return immediately, elapsed={:?}",
        t0.elapsed()
    );
    assert_eq!(api.parked_version_waiters(), 2);

    // Release parked waiters cleanly by bumping the directory version.
    let bump = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"cap.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-cap","tenant_id":10,"network_id":10,"scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(bump.status, 201, "body={}", bump.body);
    let r1 = w1.join().expect("w1");
    let r2 = w2.join().expect("w2");
    assert_eq!(r1.status, 200, "r1={}", r1.body);
    assert_eq!(r2.status, 200, "r2={}", r2.body);
}

// ============================================================================
// 5. Service-scoped replica pool state across multiple hostnames (Issue #1750)
// ============================================================================

#[test]
fn multi_hostname_service_omitted_fields_inherit_explicit_empty_clears_and_delete_resets() {
    let tenants = TenantRegistry::new();
    for (tid, name) in [(10u64, "tenant-a"), (20u64, "tenant-b")] {
        tenants
            .create_tenant(TenantRecord::new(tid, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let key_a = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let key_b = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants)
    .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap());
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    // Create real sandboxes owned by tenant 10 so B3 tenant validation genuinely passes.
    let job1_resp = http_req(addr, Some(&key_a), "POST", "/v1/sandboxes", "{}");
    assert_eq!(job1_resp.status, 201, "body={}", job1_resp.body);
    let job1 = json_str(&job1_resp.body, "job_id").unwrap();
    let job2_resp = http_req(addr, Some(&key_a), "POST", "/v1/sandboxes", "{}");
    assert_eq!(job2_resp.status, 201, "body={}", job2_resp.body);
    let job2 = json_str(&job2_resp.body, "job_id").unwrap();

    for id in [&job1, &job2] {
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(
                parse_job_id(id),
                1,
                Attempt(1),
                PlacementEpoch(1),
                0,
                0,
                1_000,
            ),
        )
        .unwrap();
    }

    // 1. Create hostname A with full non-default pool settings and one replica.
    let create_a = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"a.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-shared","network_id":10,"balancing_policy":"least_in_flight","scale_from_zero":true,"drain_timeout_ms":12345,"hold_timeout_ms":9000,"max_held":24,"auth_mode":"public","replicas":[{{"job_id":"{job1}","endpoint":"127.0.0.1:19301","state":"ready","reported_load_score":3}}]}}}}"#
        ),
    );
    assert_eq!(create_a.status, 201, "body={}", create_a.body);

    // 2. Add second hostname B omitting every optional pool field: must inherit all members and settings.
    let create_b = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-shared"}}"#,
    );
    assert_eq!(create_b.status, 201, "body={}", create_b.body);
    let v_b = json_u64(&create_b.body, "directory_version").unwrap();

    let lookup = |host: &str| {
        http_req(
            addr,
            Some(ADMIN_KEY),
            "GET",
            &format!("/v1/ingress/lookup?host={host}"),
            "",
        )
    };
    let la = lookup("a.apps.rvisor.local");
    let lb = lookup("b.apps.rvisor.local");
    assert_eq!(la.status, 200, "la={}", la.body);
    assert_eq!(lb.status, 200, "lb={}", lb.body);
    assert_eq!(json_u64(&la.body, "directory_version"), Some(v_b));
    assert_eq!(json_u64(&lb.body, "directory_version"), Some(v_b));
    for resp in [&la.body, &lb.body] {
        assert!(resp.contains(r#""endpoint":"127.0.0.1:19301""#), "{resp}");
        assert!(resp.contains(r#""kind":"least_in_flight""#), "{resp}");
        assert!(resp.contains(r#""scale_from_zero":true"#), "{resp}");
        assert_eq!(json_u64(resp, "drain_timeout_ms"), Some(12345));
        assert_eq!(json_u64(resp, "hold_timeout_ms"), Some(9000));
        assert_eq!(json_u64(resp, "max_held"), Some(24));
        assert_eq!(json_str(resp, "auth_mode").as_deref(), Some("public"));
    }

    // 3. Upsert through B with [r1, r2]: one version bump updates both A and B.
    let up_b = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"b.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-shared","replicas":[{{"job_id":"{job1}","endpoint":"127.0.0.1:19301","state":"ready"}},{{"job_id":"{job2}","endpoint":"127.0.0.1:19302","state":"ready"}}]}}}}"#
        ),
    );
    assert_eq!(up_b.status, 201, "body={}", up_b.body);
    let v_up = json_u64(&up_b.body, "directory_version").unwrap();
    assert_eq!(v_up, v_b + 1);
    let la2 = lookup("a.apps.rvisor.local");
    let lb2 = lookup("b.apps.rvisor.local");
    assert_eq!(json_u64(&la2.body, "directory_version"), Some(v_up));
    assert_eq!(json_u64(&lb2.body, "directory_version"), Some(v_up));
    for resp in [&la2.body, &lb2.body] {
        assert!(resp.contains(r#""endpoint":"127.0.0.1:19301""#), "{resp}");
        assert!(resp.contains(r#""endpoint":"127.0.0.1:19302""#), "{resp}");
        assert!(resp.contains(r#""kind":"least_in_flight""#), "{resp}");
        assert_eq!(json_u64(resp, "hold_timeout_ms"), Some(9000));
        assert_eq!(json_u64(resp, "max_held"), Some(24));
        assert_eq!(json_str(resp, "auth_mode").as_deref(), Some("public"));
    }

    // 4. Changing each pool field through one hostname is visible through the other.
    let patch_via = |host: &str, extra: &str| {
        let body = format!(
            r#"{{"hostname":"{host}","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-shared",{extra}}}}}"#
        );
        let r = http_req(addr, Some(ADMIN_KEY), "PUT", "/v1/ingress/routes", &body);
        assert_eq!(r.status, 201, "host={host} extra={extra} body={}", r.body);
    };
    patch_via(
        "a.apps.rvisor.local",
        r#""balancing_policy":{"kind":"bounded_consistent_hash","key":"hdr","load_bound":140}"#,
    );
    assert!(
        lookup("b.apps.rvisor.local")
            .body
            .contains(r#""key":"hdr""#)
    );
    patch_via("b.apps.rvisor.local", r#""scale_from_zero":false"#);
    assert!(
        lookup("a.apps.rvisor.local")
            .body
            .contains(r#""scale_from_zero":false"#)
    );
    patch_via("a.apps.rvisor.local", r#""drain_timeout_ms":7777"#);
    assert_eq!(
        json_u64(&lookup("b.apps.rvisor.local").body, "drain_timeout_ms"),
        Some(7777)
    );
    patch_via("b.apps.rvisor.local", r#""hold_timeout_ms":4500"#);
    assert_eq!(
        json_u64(&lookup("a.apps.rvisor.local").body, "hold_timeout_ms"),
        Some(4500)
    );
    patch_via("a.apps.rvisor.local", r#""max_held":12"#);
    assert_eq!(
        json_u64(&lookup("b.apps.rvisor.local").body, "max_held"),
        Some(12)
    );
    patch_via("b.apps.rvisor.local", r#""auth_mode":"bearer_token""#);
    assert_eq!(
        json_str(&lookup("a.apps.rvisor.local").body, "auth_mode").as_deref(),
        Some("bearer_token")
    );
    patch_via("a.apps.rvisor.local", r#""network_id":77"#);
    assert_eq!(
        json_u64(&lookup("b.apps.rvisor.local").body, "network_id"),
        Some(77)
    );
    // Restore tenant 10's own network_id before tenant 10 empties replicas omitting `network_id`.
    patch_via("a.apps.rvisor.local", r#""network_id":10"#);
    assert_eq!(
        json_u64(&lookup("b.apps.rvisor.local").body, "network_id"),
        Some(10)
    );

    // 5. Explicit `"replicas": []` empties both hostnames (works for tenant caller
    //    omitting `network_id` when the service is on the caller's owned network).
    let empty_resp = http_req(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-shared","replicas":[]}}"#,
    );
    assert_eq!(empty_resp.status, 201, "body={}", empty_resp.body);
    for host in ["a.apps.rvisor.local", "b.apps.rvisor.local"] {
        let resp = lookup(host);
        assert!(
            resp.body.contains(r#""replicas":[]"#),
            "host={host} {}",
            resp.body
        );
    }

    // 6. Another tenant still cannot use `svc-shared` (with omitted or explicit fields).
    let hijack = http_req(
        addr,
        Some(&key_b),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"evil.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-shared"}}"#,
    );
    assert_eq!(hijack.status, 403, "body={}", hijack.body);

    // 7. Deleting one hostname keeps the other with the same pool state.
    let del_a = http_req(
        addr,
        Some(&key_a),
        "DELETE",
        "/v1/ingress/routes?host=a.apps.rvisor.local",
        "",
    );
    assert_eq!(del_a.status, 200, "body={}", del_a.body);
    assert_eq!(lookup("a.apps.rvisor.local").status, 404);
    let lb_after_del = lookup("b.apps.rvisor.local");
    assert_eq!(lb_after_del.status, 200, "body={}", lb_after_del.body);
    assert_eq!(json_u64(&lb_after_del.body, "drain_timeout_ms"), Some(7777));
    assert_eq!(json_u64(&lb_after_del.body, "hold_timeout_ms"), Some(4500));
    assert_eq!(json_u64(&lb_after_del.body, "max_held"), Some(12));

    // 8. Deleting the last hostname removes the service's state; re-creating starts from defaults.
    let del_b = http_req(
        addr,
        Some(&key_a),
        "DELETE",
        "/v1/ingress/routes?host=b.apps.rvisor.local",
        "",
    );
    assert_eq!(del_b.status, 200, "body={}", del_b.body);
    assert_eq!(lookup("b.apps.rvisor.local").status, 404);

    let recreate = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"c.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-shared"}}"#,
    );
    assert_eq!(recreate.status, 201, "body={}", recreate.body);
    let lc = lookup("c.apps.rvisor.local");
    assert_eq!(lc.status, 200, "body={}", lc.body);
    assert!(lc.body.contains(r#""kind":"round_robin""#), "{}", lc.body);
    assert!(
        lc.body.contains(r#""scale_from_zero":false"#),
        "{}",
        lc.body
    );
    assert_eq!(json_u64(&lc.body, "drain_timeout_ms"), Some(10_000));
    assert!(!lc.body.contains("hold_timeout_ms"), "{}", lc.body);
    assert!(!lc.body.contains("max_held"), "{}", lc.body);
    assert!(lc.body.contains(r#""replicas":[]"#), "{}", lc.body);
    assert_eq!(
        json_str(&lc.body, "auth_mode").as_deref(),
        Some("bearer_token")
    );
    assert_eq!(json_u64(&lc.body, "network_id"), Some(10));
}

#[test]
fn wakeup_by_either_hostname_sees_ready_member_written_through_other() {
    let (api, _) = start_api(None);
    let addr = api.local_addr();

    // Register cold service on A, then attach B omitting pool fields.
    let r_a = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"wake-a.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-multi-wake","scale_from_zero":true,"replicas":[]}}"#,
    );
    assert_eq!(r_a.status, 201, "body={}", r_a.body);
    let r_b = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"wake-b.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-multi-wake"}}"#,
    );
    assert_eq!(r_b.status, 201, "body={}", r_b.body);

    // Park a blocking wakeup naming hostname A, then write a ready replica through hostname B.
    let wake_stream = connect_and_send_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-multi-wake","hostname":"wake-a.apps.rvisor.local","timeout_ms":2000,"wait":true}"#,
        Duration::from_secs(5),
    );
    let wake_handle = thread::spawn(move || read_http_resp(wake_stream));
    wait_for_wake_demand(&api, "svc-multi-wake", Duration::from_secs(5));

    let write_b = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"wake-b.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-multi-wake","replicas":[{"job_id":"job-0000000000000019","endpoint":"127.0.0.1:19401","state":"ready"}]}}"#,
    );
    assert_eq!(write_b.status, 201, "body={}", write_b.body);

    let wake_a = wake_handle.join().unwrap();
    assert_eq!(wake_a.status, 200, "wake via A failed: {}", wake_a.body);
    assert!(
        wake_a.body.contains(r#""endpoint":"127.0.0.1:19401""#),
        "body={}",
        wake_a.body
    );

    // Immediate wake via either hostname sees the same member.
    for host in ["wake-a.apps.rvisor.local", "wake-b.apps.rvisor.local"] {
        let w = http_req(
            addr,
            Some(ADMIN_KEY),
            "POST",
            "/v1/internal/ingress/wakeup",
            &format!(
                r#"{{"service_id":"svc-multi-wake","hostname":"{host}","timeout_ms":500,"wait":true}}"#
            ),
        );
        assert_eq!(w.status, 200, "host={host} body={}", w.body);
        assert!(
            w.body.contains(r#""endpoint":"127.0.0.1:19401""#),
            "host={host} body={}",
            w.body
        );
    }

    // Empty via A, then write a new ready member via A and verify wake via B finds it.
    let empty_a = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"wake-a.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-multi-wake","replicas":[]}}"#,
    );
    assert_eq!(empty_a.status, 201, "body={}", empty_a.body);

    let write_a = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"wake-a.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-multi-wake","replicas":[{"job_id":"job-000000000000001a","endpoint":"127.0.0.1:19402","state":"ready"}]}}"#,
    );
    assert_eq!(write_a.status, 201, "body={}", write_a.body);

    let wake_b = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/ingress/wakeup",
        r#"{"service_id":"svc-multi-wake","hostname":"wake-b.apps.rvisor.local","timeout_ms":500,"wait":true}"#,
    );
    assert_eq!(wake_b.status, 200, "wake via B failed: {}", wake_b.body);
    assert!(
        wake_b.body.contains(r#""endpoint":"127.0.0.1:19402""#),
        "body={}",
        wake_b.body
    );
}

fn parse_job_id(s: &str) -> JobId {
    s.parse::<JobId>().expect("job id text")
}

#[test]
fn tenant_cannot_inherit_foreign_network_or_replica_on_replica_pool_upsert() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    for (tid, name) in [(10u64, "alpha"), (20u64, "beta")] {
        tenants
            .create_tenant(TenantRecord::new(tid, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let key_a = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let key_b = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(tenants)
        .with_ingress(dir.clone()),
    )
    .expect("start api");
    let addr = api.local_addr();

    // Create one real sandbox for tenant 10 (unplaced -> default network 10) and one for tenant 20.
    let job_a_resp = http_req(addr, Some(&key_a), "POST", "/v1/sandboxes", "{}");
    assert_eq!(job_a_resp.status, 201, "body={}", job_a_resp.body);
    let job_a = json_str(&job_a_resp.body, "job_id").unwrap();

    let job_b_resp = http_req(addr, Some(&key_b), "POST", "/v1/sandboxes", "{}");
    assert_eq!(job_b_resp.status, 201, "body={}", job_b_resp.body);
    let job_b = json_str(&job_b_resp.body, "job_id").unwrap();
    shared_log
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(
                parse_job_id(&job_b),
                1,
                Attempt(1),
                PlacementEpoch(1),
                2002,
                0,
                1_000,
            ),
        )
        .unwrap();

    let lookup = |host: &str| {
        http_req(
            addr,
            Some(ADMIN_KEY),
            "GET",
            &format!("/v1/ingress/lookup?host={host}"),
            "",
        )
    };

    // Case (a1): Admin writes a foreign tenant's replica on tenant 10's service;
    // tenant 10 omits both `network_id` and `replicas` when adding a second host.
    // Must be refused without revealing tenant 20's job_id.
    let seed_foreign_rep = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"a1.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-foreign-rep","network_id":10,"replicas":[{{"job_id":"{job_b}","endpoint":"127.0.0.1:19501","state":"ready"}}]}}}}"#
        ),
    );
    assert_eq!(
        seed_foreign_rep.status, 201,
        "body={}",
        seed_foreign_rep.body
    );
    let v_before_a1 = dir.directory_version();
    let r_a1 = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"b1.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-foreign-rep"}}"#,
    );
    assert_eq!(
        r_a1.status, 403,
        "case (a1) must reject inherited foreign replica; body={}",
        r_a1.body
    );
    assert!(
        r_a1.body.contains("replicas"),
        "expected refusal naming replicas; body={}",
        r_a1.body
    );
    assert!(
        !r_a1.body.contains(&job_b),
        "must not leak foreign job_id {job_b}; body={}",
        r_a1.body
    );
    assert_eq!(lookup("b1.apps.rvisor.local").status, 404);
    assert_eq!(dir.directory_version(), v_before_a1);

    // Case (a2): Admin writes a nonexistent replica on tenant 10's service;
    // tenant 10 omits both fields. Response must match (a1) so existence is not revealed.
    let seed_missing_rep = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"a2.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-missing-rep","network_id":10,"replicas":[{"job_id":"job-00000000000009rf","endpoint":"127.0.0.1:19502","state":"ready"}]}}"#,
    );
    assert_eq!(
        seed_missing_rep.status, 201,
        "body={}",
        seed_missing_rep.body
    );
    let r_a2 = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"b2.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-missing-rep"}}"#,
    );
    assert_eq!(
        r_a2.status, 403,
        "case (a2) must reject inherited nonexistent replica; body={}",
        r_a2.body
    );
    assert_eq!(
        r_a2.body, r_a1.body,
        "foreign vs nonexistent inherited replica must produce identical body"
    );
    assert!(
        !r_a2.body.contains("job-00000000000009rf"),
        "body={}",
        r_a2.body
    );
    assert_eq!(lookup("b2.apps.rvisor.local").status, 404);

    // Case (a3): Admin writes a foreign network_id (77) on tenant 10's service (with tenant 10's own job);
    // tenant 10 omits both `network_id` and `replicas`.
    let seed_foreign_net = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"a3.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-foreign-net","network_id":77,"replicas":[{{"job_id":"{job_a}","endpoint":"127.0.0.1:19503","state":"ready"}}]}}}}"#
        ),
    );
    assert_eq!(
        seed_foreign_net.status, 201,
        "body={}",
        seed_foreign_net.body
    );
    let v_before_a3 = dir.directory_version();
    let r_a3 = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"b3.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-foreign-net"}}"#,
    );
    assert_eq!(
        r_a3.status, 403,
        "case (a3) must reject inherited foreign network_id; body={}",
        r_a3.body
    );
    assert!(r_a3.body.contains("network_id"), "body={}", r_a3.body);
    assert_eq!(lookup("b3.apps.rvisor.local").status, 404);
    assert_eq!(dir.directory_version(), v_before_a3);

    // Case (b): On that same service with network_id=77, tenant 10 PUTs `"replicas": []`
    // omitting `network_id`. Must still be refused because resolved network_id (77) != 10.
    let r_b = http_req(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"b3.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-foreign-net","replicas":[]}}"#,
    );
    assert_eq!(
        r_b.status, 403,
        "case (b) must reject inherited network_id with empty replicas; body={}",
        r_b.body
    );
    assert!(r_b.body.contains("network_id"), "body={}", r_b.body);
    assert_eq!(lookup("b3.apps.rvisor.local").status, 404);
    assert_eq!(dir.directory_version(), v_before_a3);

    // Case (a4): Foreign network_id with already-empty replicas, tenant omits both fields.
    let seed_foreign_net_empty = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"a4.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-foreign-net-empty","network_id":77,"replicas":[]}}"#,
    );
    assert_eq!(
        seed_foreign_net_empty.status, 201,
        "body={}",
        seed_foreign_net_empty.body
    );
    let r_a4 = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"b4.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-foreign-net-empty"}}"#,
    );
    assert_eq!(
        r_a4.status, 403,
        "case (a4) must reject inherited foreign network_id on empty pool; body={}",
        r_a4.body
    );
    assert!(r_a4.body.contains("network_id"), "body={}", r_a4.body);
    assert_eq!(lookup("b4.apps.rvisor.local").status, 404);

    // Positive check: tenant 10 overriding both fields to its own network & empty replicas succeeds.
    let r_ok = http_req(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"b3.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-foreign-net","network_id":10,"replicas":[]}}"#,
    );
    assert_eq!(r_ok.status, 201, "body={}", r_ok.body);
}

#[test]
fn replica_pool_wrong_type_fields_return_400_and_do_not_advance_version() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress(dir.clone()),
    )
    .expect("start api");
    let addr = api.local_addr();

    let seed = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"typed.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-types","network_id":10,"balancing_policy":"least_in_flight","scale_from_zero":true,"drain_timeout_ms":5000,"hold_timeout_ms":8000,"max_held":16,"auth_mode":"public","replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:19601","state":"ready","reported_load_score":2}]}}"#,
    );
    assert_eq!(seed.status, 201, "body={}", seed.body);
    let v0 = dir.directory_version();

    let bad_targets: &[(&str, &str)] = &[
        (
            "network_id string",
            r#""service_id":"svc-types","network_id":"abc""#,
        ),
        (
            "network_id bool",
            r#""service_id":"svc-types","network_id":true"#,
        ),
        (
            "network_id negative",
            r#""service_id":"svc-types","network_id":-1"#,
        ),
        (
            "network_id float",
            r#""service_id":"svc-types","network_id":1.5"#,
        ),
        (
            "network_id array",
            r#""service_id":"svc-types","network_id":[]"#,
        ),
        (
            "network_id object",
            r#""service_id":"svc-types","network_id":{}"#,
        ),
        (
            "target.tenant_id string",
            r#""service_id":"svc-types","tenant_id":"10""#,
        ),
        (
            "target.tenant_id bool",
            r#""service_id":"svc-types","tenant_id":true"#,
        ),
        (
            "target.tenant_id negative",
            r#""service_id":"svc-types","tenant_id":-1"#,
        ),
        ("service_id number", r#""service_id":123"#),
        ("service_id bool", r#""service_id":true"#),
        (
            "balancing_policy number",
            r#""service_id":"svc-types","balancing_policy":123"#,
        ),
        (
            "balancing_policy bool",
            r#""service_id":"svc-types","balancing_policy":true"#,
        ),
        (
            "balancing_policy array",
            r#""service_id":"svc-types","balancing_policy":[]"#,
        ),
        (
            "balancing_policy.kind number",
            r#""service_id":"svc-types","balancing_policy":{"kind":123}"#,
        ),
        (
            "balancing_policy.key number",
            r#""service_id":"svc-types","balancing_policy":{"kind":"bounded_consistent_hash","key":123}"#,
        ),
        (
            "balancing_policy.key bool",
            r#""service_id":"svc-types","balancing_policy":{"kind":"bounded_consistent_hash","key":true}"#,
        ),
        (
            "balancing_policy.load_bound string",
            r#""service_id":"svc-types","balancing_policy":{"kind":"bounded_consistent_hash","load_bound":"125"}"#,
        ),
        (
            "scale_from_zero string",
            r#""service_id":"svc-types","scale_from_zero":"true""#,
        ),
        (
            "scale_from_zero number",
            r#""service_id":"svc-types","scale_from_zero":1"#,
        ),
        (
            "drain_timeout_ms string",
            r#""service_id":"svc-types","drain_timeout_ms":"5000""#,
        ),
        (
            "drain_timeout_ms bool",
            r#""service_id":"svc-types","drain_timeout_ms":true"#,
        ),
        (
            "drain_timeout_ms negative",
            r#""service_id":"svc-types","drain_timeout_ms":-1"#,
        ),
        (
            "hold_timeout_ms string",
            r#""service_id":"svc-types","hold_timeout_ms":"5000""#,
        ),
        (
            "hold_timeout_ms bool",
            r#""service_id":"svc-types","hold_timeout_ms":true"#,
        ),
        (
            "hold_timeout_ms negative",
            r#""service_id":"svc-types","hold_timeout_ms":-1"#,
        ),
        (
            "max_held string",
            r#""service_id":"svc-types","max_held":"16""#,
        ),
        (
            "max_held bool",
            r#""service_id":"svc-types","max_held":true"#,
        ),
        (
            "max_held negative",
            r#""service_id":"svc-types","max_held":-1"#,
        ),
        (
            "auth_mode number",
            r#""service_id":"svc-types","auth_mode":123"#,
        ),
        (
            "auth_mode bool",
            r#""service_id":"svc-types","auth_mode":true"#,
        ),
        (
            "replicas string",
            r#""service_id":"svc-types","replicas":"[]""#,
        ),
        (
            "replicas object",
            r#""service_id":"svc-types","replicas":{}"#,
        ),
        (
            "replicas bool",
            r#""service_id":"svc-types","replicas":true"#,
        ),
        (
            "replica item string",
            r#""service_id":"svc-types","replicas":["not-an-object"]"#,
        ),
        (
            "replica.job_id number",
            r#""service_id":"svc-types","replicas":[{"job_id":123,"endpoint":"127.0.0.1:8080"}]"#,
        ),
        (
            "replica.endpoint number",
            r#""service_id":"svc-types","replicas":[{"job_id":"job-0000000000000001","endpoint":8080}]"#,
        ),
        (
            "replica.state number",
            r#""service_id":"svc-types","replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:8080","state":123}]"#,
        ),
        (
            "replica.state bool",
            r#""service_id":"svc-types","replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:8080","state":true}]"#,
        ),
        (
            "replica.reported_load_score string",
            r#""service_id":"svc-types","replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:8080","reported_load_score":"5"}]"#,
        ),
        (
            "replica.reported_load_score negative",
            r#""service_id":"svc-types","replicas":[{"job_id":"job-0000000000000001","endpoint":"127.0.0.1:8080","reported_load_score":-1}]"#,
        ),
    ];

    for method in ["POST", "PUT"] {
        for &(label, fields) in bad_targets {
            let body = format!(
                r#"{{"hostname":"typed-bad.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool",{fields}}}}}"#
            );
            let resp = http_req(addr, Some(ADMIN_KEY), method, "/v1/ingress/routes", &body);
            assert_eq!(
                resp.status, 400,
                "method={method} case={label} expected 400, got {} body={}",
                resp.status, resp.body
            );
            assert_eq!(
                dir.directory_version(),
                v0,
                "method={method} case={label} must not advance directory_version"
            );
        }
    }

    let lookup_bad = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=typed-bad.apps.rvisor.local",
        "",
    );
    assert_eq!(lookup_bad.status, 404);
    assert_eq!(dir.directory_version(), v0);
}

#[test]
fn admin_reowning_sole_service_host_starts_from_defaults_without_inheriting_prior_tenant() {
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start api");
    let addr = api.local_addr();

    let create_a = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"move.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-reown","network_id":1001,"balancing_policy":"least_in_flight","scale_from_zero":true,"drain_timeout_ms":12345,"hold_timeout_ms":9000,"max_held":24,"auth_mode":"public","replicas":[{"job_id":"job-000000000000002d","endpoint":"127.0.0.1:19777","state":"ready","reported_load_score":5}]}}"#,
    );
    assert_eq!(create_a.status, 201, "body={}", create_a.body);

    // Admin moves the service's only hostname from tenant 10 to tenant 20 with a patch
    // omitting all optional pool fields. Tenant 20 must start from defaults, not tenant 10's pool.
    let move_to_b = http_req(
        addr,
        Some(ADMIN_KEY),
        "PUT",
        "/v1/ingress/routes",
        r#"{"hostname":"move.apps.rvisor.local","tenant_id":20,"target":{"kind":"replica_pool","service_id":"svc-reown"}}"#,
    );
    assert_eq!(move_to_b.status, 201, "body={}", move_to_b.body);

    let lookup = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/ingress/lookup?host=move.apps.rvisor.local",
        "",
    );
    assert_eq!(lookup.status, 200, "body={}", lookup.body);
    assert_eq!(json_u64(&lookup.body, "tenant_id"), Some(20));
    assert_eq!(json_u64(&lookup.body, "network_id"), Some(20));
    assert!(
        lookup.body.contains(r#""kind":"round_robin""#),
        "{}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""scale_from_zero":false"#),
        "{}",
        lookup.body
    );
    assert_eq!(json_u64(&lookup.body, "drain_timeout_ms"), Some(10_000));
    assert!(!lookup.body.contains("hold_timeout_ms"), "{}", lookup.body);
    assert!(!lookup.body.contains("max_held"), "{}", lookup.body);
    assert_eq!(
        json_str(&lookup.body, "auth_mode").as_deref(),
        Some("bearer_token")
    );
    assert!(lookup.body.contains(r#""replicas":[]"#), "{}", lookup.body);
    assert!(
        !lookup.body.contains("job-000000000000002d"),
        "{}",
        lookup.body
    );
    assert!(!lookup.body.contains("127.0.0.1:19777"), "{}", lookup.body);
}

#[test]
fn cross_tenant_service_id_patch_returns_ownership_refusal_without_leaking_owner_pool() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    for (tid, name) in [(10u64, "alpha"), (20u64, "beta")] {
        tenants
            .create_tenant(TenantRecord::new(tid, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let key_a = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let key_b = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start api");
    let addr = api.local_addr();

    // Tenant A creates a real sandbox placed on network 1001 and registers `svc-owned-by-a`.
    let job_a_resp = http_req(addr, Some(&key_a), "POST", "/v1/sandboxes", "{}");
    assert_eq!(job_a_resp.status, 201, "body={}", job_a_resp.body);
    let job_a = json_str(&job_a_resp.body, "job_id").unwrap();
    shared_log
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(
                parse_job_id(&job_a),
                1,
                Attempt(1),
                PlacementEpoch(1),
                1001,
                0,
                1_000,
            ),
        )
        .unwrap();

    let create_a = http_req(
        addr,
        Some(&key_a),
        "POST",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"a-own.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-owned-by-a","network_id":1001,"replicas":[{{"job_id":"{job_a}","endpoint":"127.0.0.1:19888","state":"ready"}}]}}}}"#
        ),
    );
    assert_eq!(create_a.status, 201, "body={}", create_a.body);

    // Tenant B posts routes for tenant A's `service_id` with omitted fields.
    // Must get the existing service ownership refusal, before any check that could name A's jobs,
    // and without leaking A's job_id or network_id.
    for (host, target_body) in [
        (
            "b-steal1.apps.rvisor.local",
            r#"{"kind":"replica_pool","service_id":"svc-owned-by-a","network_id":20}"#,
        ),
        (
            "b-steal2.apps.rvisor.local",
            r#"{"kind":"replica_pool","service_id":"svc-owned-by-a"}"#,
        ),
    ] {
        let body = format!(r#"{{"hostname":"{host}","target":{target_body}}}"#);
        let resp = http_req(addr, Some(&key_b), "POST", "/v1/ingress/routes", &body);
        assert_eq!(resp.status, 403, "host={host} body={}", resp.body);
        assert!(
            resp.body.contains("already owned by another tenant"),
            "host={host} expected ownership refusal, got body={}",
            resp.body
        );
        assert!(
            !resp.body.contains(&job_a),
            "host={host} leaked tenant A job_id {job_a}; body={}",
            resp.body
        );
        assert!(
            !resp.body.contains("1001"),
            "host={host} leaked tenant A network_id 1001; body={}",
            resp.body
        );
        let lookup = http_req(
            addr,
            Some(ADMIN_KEY),
            "GET",
            &format!("/v1/ingress/lookup?host={host}"),
            "",
        );
        assert_eq!(lookup.status, 404, "host={host} must not have been written");
    }
}
