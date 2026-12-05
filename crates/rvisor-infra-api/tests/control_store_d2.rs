#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 3B Deliverable D2 (`#1555`, `#1636`, `#1669`,
//! `#1571`, `#1379`):
//! 1. Two `ApiServer` fronts sharing one `rvisor-infra-data` server (`rvisor.control`)
//!    propagate tenant API key and router-token revocations in `< 1s` via `DictChanges`.
//! 2. `rvisor-lease` / `rvisor-infra-data` singleton leases elect strictly one `idle_pause`
//!    sweeper and one `tunnel_watcher` across two fronts, with clean failover on shutdown.
//! 3. Bounded shard outbox enforces strict entry/byte caps under flood load, flushes real
//!    per-project Parquet history segments via `rvisor_blob::segment`, and queries seamlessly
//!    across bounded `Dict(capacity, ttl_ms)` hot cache + cold Parquet with strict
//!    `ProjectId` (`ProjectId`) isolation.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::segment::{
    ExitedJobRecord, LogChunkRecord, MetricPointRecord, UsageIntervalRecord,
};
use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, HistoryOutboxConfig, HistoryStoreConfig,
    OutboxOverflowPolicy, RevocationEvent, TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_data::{
    DataServer, DataServerHandle, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint,
    LocalWalDataLog, SystemClock,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

const ADMIN_KEY: &str = "d2-control-store-admin-key";

struct RawResponse {
    status: u16,
    body: String,
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_part) = text.split_once("\r\n\r\n").expect("http framing");
    let status_line = head.split("\r\n").next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    RawResponse {
        status,
        body: body_part.to_owned(),
    }
}

fn start_data_server(dir: &std::path::Path) -> DataServerHandle {
    let wal_dir = dir.join("data-wal");
    let blob_dir = dir.join("data-blobs");
    fs::create_dir_all(&wal_dir).expect("create wal dir");
    fs::create_dir_all(&blob_dir).expect("create blob dir");
    let wal =
        Arc::new(LocalWalDataLog::open(&wal_dir, DurabilityMode::InMemory).expect("open data wal"));
    let blobs: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open data blobs"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal,
            blobs,
            Arc::new(SystemClock::new()),
        )
        .expect("open data service"),
    );
    DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind data server")
        .spawn()
}

fn make_tenant(tenant_id: u64, name: &str) -> TenantRecord {
    TenantRecord {
        tenant_id,
        name: name.to_owned(),
        quota_mode: rvisor_infra_api::router::TenantQuotaMode::HomeShard,
        enabled: true,
        on_demand: TierQuota::default_on_demand(),
        spot: TierQuota::default_spot(),
        batch: TierQuota::default_batch(),
        global_rate_limit: None,
        created_at_unix_ms: 1_700_000_000_000,
    }
}

fn embedded_backend(dir: &std::path::Path, label: &str) -> ApiBackend {
    let log_dir = dir.join(format!("log-{label}"));
    fs::create_dir_all(&log_dir).expect("create log dir");
    let shard = ShardLog::open(&log_dir, 0, LeaderTerm(1)).expect("open shard log");
    ApiBackend::EmbeddedLog(SharedShardLog::new(shard))
}

#[test]
fn two_fronts_propagate_api_key_and_router_token_revocation_under_1s_via_dict_changes() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-d2-revocation-")
        .tempdir()
        .expect("tempdir");
    let data_server = start_data_server(dir.path());
    let data_addr = data_server.bound_addr().to_string();

    let tenants_a = TenantRegistry::new();
    tenants_a
        .create_tenant(make_tenant(1, "proj-one"))
        .expect("create tenant a");
    let key_a = tenants_a
        .register_api_key(1, "shared-key", "rvk_shared_secret_value_1")
        .expect("register key a");

    let tenants_b = TenantRegistry::new();
    tenants_b
        .create_tenant(make_tenant(1, "proj-one"))
        .expect("create tenant b");
    let key_b = tenants_b
        .register_api_key(1, "shared-key", "rvk_shared_secret_value_1")
        .expect("register key b");
    assert_eq!(key_a.metadata.key_id, key_b.metadata.key_id);

    let front_b_callbacks = Arc::new(AtomicU64::new(0));
    let cb_counter = Arc::clone(&front_b_callbacks);

    let mut front_a = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            embedded_backend(dir.path(), "a"),
        )
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants_a)
        .with_data_addrs(vec![data_addr.clone()])
        .with_singleton_lease_ttl_ms(600),
    )
    .expect("start front a");

    let mut front_b = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            embedded_backend(dir.path(), "b"),
        )
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants_b)
        .with_data_addrs(vec![data_addr])
        .with_singleton_lease_ttl_ms(600)
        .with_revocation_callback(Arc::new(move |_ev: &RevocationEvent| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
        })),
    )
    .expect("start front b");

    // Wait for Front B's DictChanges watcher to finish initial handshake.
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    while !front_b.is_revocation_watcher_ready() && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        front_b.is_revocation_watcher_ready(),
        "Front B revocation watcher should become ready"
    );

    // 1. Confirm tenant API key works on Front B before revocation.
    let auth_header = format!("Bearer {}", key_b.plaintext_key);
    let ok_resp = http_send(
        front_b.local_addr(),
        "GET",
        "/v1/quotas",
        &[("Authorization", &auth_header)],
        "",
    );
    assert_eq!(ok_resp.status, 200, "body={}", ok_resp.body);

    // 2. Revoke tenant API key on Front A and assert propagation to Front B in < 1s.
    let admin_header = format!("Bearer {ADMIN_KEY}");
    let revoke_path = format!("/internal/v1/tenants/1/keys/{}", key_a.metadata.key_id);
    let start = Instant::now();
    let del_resp = http_send(
        front_a.internal_addr(),
        "DELETE",
        &revoke_path,
        &[("Authorization", &admin_header)],
        "",
    );
    assert_eq!(del_resp.status, 200, "body={}", del_resp.body);

    let mut propagated_in = None;
    let deadline = start + Duration::from_secs(1);
    while Instant::now() < deadline {
        let resp = http_send(
            front_b.local_addr(),
            "GET",
            "/v1/quotas",
            &[("Authorization", &auth_header)],
            "",
        );
        if resp.status == 401 {
            propagated_in = Some(start.elapsed());
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let elapsed = propagated_in.expect("API key revocation must propagate to Front B in < 1s");
    assert!(
        elapsed < Duration::from_secs(1),
        "expected <1s propagation, got {elapsed:?}"
    );
    assert!(front_b_callbacks.load(Ordering::Acquire) >= 1);

    // 3. Issue a router token on Front A, mirror it on Front B, revoke on Front A, and verify
    //    Front B invalidates it in < 1s via DictChanges.
    let issued_rt = front_a
        .router_tokens()
        .issue(1, "svc-edge", "primary", 1_700_000_000_000)
        .expect("issue router token");
    // Mirror the same token ID/material via a direct ControlStore revocation event test:
    let issued_rt_b = front_b
        .router_tokens()
        .issue(1, "svc-edge", "peer", 1_700_000_000_000)
        .expect("issue router token b");
    assert!(
        front_b
            .router_tokens()
            .authenticate(&issued_rt_b.token)
            .is_some()
    );

    let rt_start = Instant::now();
    // Publish router-token revocation from Front A's ControlStore (same path as DELETE handler).
    front_a
        .control_store()
        .expect("control store")
        .publish_revocation(&RevocationEvent::RouterToken {
            project_id: 1,
            service_id: "svc-edge".to_owned(),
            token_id: issued_rt_b.metadata.token_id.clone(),
            revoked_at_unix_ms: 1_700_000_000_500,
        })
        .expect("publish router token revocation");

    let mut rt_propagated = None;
    let rt_deadline = rt_start + Duration::from_secs(1);
    while Instant::now() < rt_deadline {
        if front_b
            .router_tokens()
            .authenticate(&issued_rt_b.token)
            .is_none()
        {
            rt_propagated = Some(rt_start.elapsed());
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        rt_propagated.is_some(),
        "router token revocation must propagate to Front B in < 1s"
    );

    // Also exercise the HTTP DELETE router-token endpoint on Front A.
    let rt_del = http_send(
        front_a.internal_addr(),
        "DELETE",
        &format!(
            "/internal/v1/services/svc-edge/router-tokens/{}",
            issued_rt.metadata.token_id
        ),
        &[("Authorization", &admin_header)],
        "",
    );
    assert_eq!(rt_del.status, 200, "body={}", rt_del.body);

    front_b.shutdown();
    front_a.shutdown();
    data_server.shutdown();
}

#[test]
fn two_fronts_elect_singleton_idle_pause_and_tunnel_watcher_with_failover() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-d2-singletons-")
        .tempdir()
        .expect("tempdir");
    let data_server = start_data_server(dir.path());
    let data_addr = data_server.bound_addr().to_string();

    let mut front_a = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            embedded_backend(dir.path(), "a"),
        )
        .with_data_addrs(vec![data_addr.clone()])
        .with_singleton_lease_ttl_ms(600)
        .with_idle_pause_sweep_interval(Some(Duration::from_millis(25)))
        .with_tunnel_watch_interval(Duration::from_millis(25)),
    )
    .expect("start front a");

    let mut front_b = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            embedded_backend(dir.path(), "b"),
        )
        .with_data_addrs(vec![data_addr])
        .with_singleton_lease_ttl_ms(600)
        .with_idle_pause_sweep_interval(Some(Duration::from_millis(25)))
        .with_tunnel_watch_interval(Duration::from_millis(25)),
    )
    .expect("start front b");

    // Mutual exclusion: strictly ONE front holds each singleton lease at a time.
    assert!(
        front_a.is_idle_pause_leader() ^ front_b.is_idle_pause_leader(),
        "exactly one front must hold idle_pause lease (a={}, b={})",
        front_a.is_idle_pause_leader(),
        front_b.is_idle_pause_leader()
    );
    assert!(
        front_a.is_tunnel_watcher_leader() ^ front_b.is_tunnel_watcher_leader(),
        "exactly one front must hold tunnel_watcher lease (a={}, b={})",
        front_a.is_tunnel_watcher_leader(),
        front_b.is_tunnel_watcher_leader()
    );

    // Front A started first and synchronously acquired both leases.
    assert!(front_a.is_idle_pause_leader());
    assert!(front_a.is_tunnel_watcher_leader());
    assert!(!front_b.is_idle_pause_leader());
    assert!(!front_b.is_tunnel_watcher_leader());

    let idle_tok_a = front_a
        .idle_pause_lease()
        .fencing_token()
        .expect("idle token a");
    let tunnel_tok_a = front_a
        .tunnel_watcher_lease()
        .fencing_token()
        .expect("tunnel token a");

    // Shut down Front A -> Front B must cleanly take over both singleton leases.
    front_a.shutdown();
    assert!(!front_a.is_idle_pause_leader());
    assert!(!front_a.is_tunnel_watcher_leader());

    let deadline = Instant::now() + Duration::from_secs(2);
    while !(front_b.is_idle_pause_leader() && front_b.is_tunnel_watcher_leader())
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        front_b.is_idle_pause_leader(),
        "Front B must acquire idle_pause singleton lease after Front A shuts down"
    );
    assert!(
        front_b.is_tunnel_watcher_leader(),
        "Front B must acquire tunnel_watcher singleton lease after Front A shuts down"
    );

    let idle_tok_b = front_b
        .idle_pause_lease()
        .fencing_token()
        .expect("idle token b");
    let tunnel_tok_b = front_b
        .tunnel_watcher_lease()
        .fencing_token()
        .expect("tunnel token b");
    assert!(idle_tok_b.0 > idle_tok_a.0);
    assert!(tunnel_tok_b.0 > tunnel_tok_a.0);

    front_b.shutdown();
    data_server.shutdown();
}

#[test]
fn bounded_outbox_parquet_history_hot_cache_and_cross_tenant_usage_isolation() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-d2-history-")
        .tempdir()
        .expect("tempdir");
    let data_server = start_data_server(dir.path());
    let data_addr = data_server.bound_addr().to_string();

    let hist_blob_dir = dir.path().join("history-blobs");
    fs::create_dir_all(&hist_blob_dir).expect("create history blob dir");
    let hist_blobs: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&hist_blob_dir).expect("open history blobs"));

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(make_tenant(1, "tenant-one"))
        .expect("create t1");
    tenants
        .create_tenant(make_tenant(2, "tenant-two"))
        .expect("create t2");
    let t1_key = tenants.issue_api_key(1, "t1").expect("issue t1 key");
    let t2_key = tenants.issue_api_key(2, "t2").expect("issue t2 key");

    let hist_cfg = HistoryStoreConfig {
        outbox: HistoryOutboxConfig {
            max_entries: 16,
            max_bytes: 8_192,
            overflow_policy: OutboxOverflowPolicy::DropOldest,
        },
        // Tiny bounded hot cache (capacity = 2) so older flushed entries are evicted from
        // `Dict(capacity, ttl_ms)` and MUST be satisfied from cold Parquet segments!
        hot_cache_capacity: 2,
        hot_cache_ttl_ms: 60_000,
        ..HistoryStoreConfig::default()
    };

    let mut api = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            embedded_backend(dir.path(), "hist"),
        )
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants)
        .with_data_addrs(vec![data_addr])
        .with_history_store_config(hist_cfg)
        .with_history_blob_store(hist_blobs),
    )
    .expect("start api");

    let history = api.history_store();

    // 1. Flood outbox with 200 records and verify strict entry & byte bounds.
    for i in 0..200u64 {
        let _ = history.record_exited_job(ExitedJobRecord {
            project_id: 1,
            job_id: format!("flood-{i:04}"),
            env: "prod".to_owned(),
            app_id: "flood-app".to_owned(),
            kind: "sandbox".to_owned(),
            exit_code: 0,
            exit_reason: "normal".to_owned(),
            started_unix_ms: 1_000 + i as i64,
            exited_unix_ms: 2_000 + i as i64,
            tags_json: "{}".to_owned(),
        });
        let st = history.outbox_stats();
        assert!(st.queued_entries <= 16, "outbox exceeded max_entries");
        assert!(st.queued_bytes <= 8_192, "outbox exceeded max_bytes");
    }
    assert!(history.outbox_stats().dropped_entries >= 184);
    let _ = history.flush(3_600_000).expect("flush flood batch");

    // 2. Record scoped exited jobs, logs, metrics, and usage intervals for Project 1 & Project 2.
    let mut ml_tags = BTreeMap::new();
    ml_tags.insert("team".to_owned(), "ml".to_owned());
    let mut infra_tags = BTreeMap::new();
    infra_tags.insert("team".to_owned(), "infra".to_owned());

    history.record_exited_job(ExitedJobRecord {
        project_id: 1,
        job_id: "job-p1-exited".to_owned(),
        env: "prod".to_owned(),
        app_id: "trainer".to_owned(),
        kind: "sandbox".to_owned(),
        exit_code: 0,
        exit_reason: "normal".to_owned(),
        started_unix_ms: 3_600_000,
        exited_unix_ms: 3_610_000,
        tags_json: r#"{"team":"ml"}"#.to_owned(),
    });
    history.record_exited_job(ExitedJobRecord {
        project_id: 2,
        job_id: "job-p2-exited".to_owned(),
        env: "prod".to_owned(),
        app_id: "trainer".to_owned(),
        kind: "sandbox".to_owned(),
        exit_code: 1,
        exit_reason: "oom".to_owned(),
        started_unix_ms: 3_600_000,
        exited_unix_ms: 3_610_000,
        tags_json: r#"{"team":"infra"}"#.to_owned(),
    });
    history.record_log_chunk(LogChunkRecord {
        project_id: 1,
        job_id: "job-p1-exited".to_owned(),
        stream: 1,
        seq: 1,
        timestamp_unix_ms: 3_605_000,
        payload: b"training complete\n".to_vec(),
    });
    history.record_metric_point(MetricPointRecord {
        project_id: 1,
        job_id: "job-p1-exited".to_owned(),
        timestamp_unix_ms: 3_605_000,
        cpu_usage_usec: 250_000,
        mem_current_bytes: 64 * 1024 * 1024,
        mem_limit_bytes: 512 * 1024 * 1024,
    });

    // 3 intervals for Project 1 (hot cache cap = 2 -> guarantees hot + cold Parquet merge!).
    for i in 0..3i64 {
        history.record_usage_interval(UsageIntervalRecord {
            project_id: 1,
            env: "prod".to_owned(),
            app_id: "trainer".to_owned(),
            release_id: "rel-1".to_owned(),
            job_id: format!("job-p1-u{i}"),
            attempt: 1,
            start_unix_ms: 3_600_000 + i * 10_000,
            end_unix_ms: 3_600_000 + (i + 1) * 10_000,
            alloc_cpu_millis: 2_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 1_000_000,
            obs_mem_mib_sec: 512,
            tags: ml_tags.clone(),
        });
    }
    // 1 interval for Project 2 (must never appear in Project 1's usage query).
    history.record_usage_interval(UsageIntervalRecord {
        project_id: 2,
        env: "prod".to_owned(),
        app_id: "trainer".to_owned(),
        release_id: "rel-1".to_owned(),
        job_id: "job-p2-u0".to_owned(),
        attempt: 1,
        start_unix_ms: 3_600_000,
        end_unix_ms: 3_610_000,
        alloc_cpu_millis: 8_000,
        alloc_mem_mib: 8_192,
        obs_cpu_usec: 4_000_000,
        obs_mem_mib_sec: 4_096,
        tags: infra_tags,
    });

    let flush = history.flush(3_700_000).expect("flush history");
    assert_eq!(flush.usage_intervals_flushed, 4);
    assert!(flush.segments_written >= 4);
    assert!(flush.catalog_blob_id.is_some());

    // 3. Query GET /v1/usage as Tenant 1 -> sees all 3 intervals (merged hot + cold, deduped).
    let t1_auth = format!("Bearer {}", t1_key.plaintext_key);
    let usage_resp = http_send(
        api.local_addr(),
        "GET",
        "/v1/usage?app_id=trainer&tag=team:ml&from_ms=3600000&to_ms=3700000",
        &[("Authorization", &t1_auth)],
        "",
    );
    assert_eq!(usage_resp.status, 200, "body={}", usage_resp.body);
    assert!(
        usage_resp.body.contains("\"project_id\":1"),
        "body={}",
        usage_resp.body
    );
    assert!(
        usage_resp.body.contains("\"interval_count\":3"),
        "expected 3 deduped intervals for project 1, body={}",
        usage_resp.body
    );

    // 4. Cross-tenant isolation: Tenant 1 cannot query Tenant 2 (`403 Forbidden`), and Tenant 1
    //    cannot see Tenant 2's exited job (`404 Not Found`).
    let cross_resp = http_send(
        api.local_addr(),
        "GET",
        "/v1/usage?tenant_id=2&from_ms=3600000&to_ms=3700000",
        &[("Authorization", &t1_auth)],
        "",
    );
    assert_eq!(cross_resp.status, 403, "body={}", cross_resp.body);

    let own_job = http_send(
        api.local_addr(),
        "GET",
        "/v1/history/jobs/job-p1-exited",
        &[("Authorization", &t1_auth)],
        "",
    );
    assert_eq!(own_job.status, 200, "body={}", own_job.body);
    assert!(own_job.body.contains("\"job_id\":\"job-p1-exited\""));

    let foreign_job = http_send(
        api.local_addr(),
        "GET",
        "/v1/history/jobs/job-p2-exited",
        &[("Authorization", &t1_auth)],
        "",
    );
    assert_eq!(foreign_job.status, 404, "body={}", foreign_job.body);

    // Tenant 2 sees its own exited job and its own usage.
    let t2_auth = format!("Bearer {}", t2_key.plaintext_key);
    let t2_job = http_send(
        api.local_addr(),
        "GET",
        "/v1/history/jobs/job-p2-exited",
        &[("Authorization", &t2_auth)],
        "",
    );
    assert_eq!(t2_job.status, 200, "body={}", t2_job.body);

    // Cold Parquet log & metric queries scoped to Project 1.
    let logs = history
        .query_job_logs(1, "job-p1-exited", None, None, None)
        .expect("query logs");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].payload, b"training complete\n");
    let metrics = history
        .query_job_metrics(1, "job-p1-exited", None, None, None)
        .expect("query metrics");
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].cpu_usage_usec, 250_000);

    // Cross-tenant log query returns empty.
    let foreign_logs = history
        .query_job_logs(2, "job-p1-exited", None, None, None)
        .expect("foreign logs");
    assert!(foreign_logs.is_empty());

    api.shutdown();
    data_server.shutdown();
}
