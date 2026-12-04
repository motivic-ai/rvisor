use rvisor_infra_autoscaler::{
    ClassSignals, FleetSignals, FunctionDiscoveryClient, FunctionDiscoveryError,
    FunctionSyncReport, PoolAutoscaler, PoolLoad, PoolReason, PoolScalerConfig, PoolSignals,
    PoolSpec, function_pool_id,
};
use rvisor_protocol::{JobRuntime, JobTier};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::harness::{
    MockAction, MockApiServer, fn_json, fn_signal, http_ok_content_length, http_status, make_config,
};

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
