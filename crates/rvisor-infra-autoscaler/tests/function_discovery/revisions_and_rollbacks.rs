use rvisor_infra_autoscaler::{
    FleetSignals, FunctionDiscoveryClient, FunctionDiscoveryError, FunctionSyncReport,
    PoolAutoscaler, function_pool_id, parse_functions_snapshot,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::harness::{MockApiServer, fn_json, fn_signal, http_ok_content_length, make_config};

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
