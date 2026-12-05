use std::net::SocketAddr;
use std::sync::Arc;

use rvisor_protocol::JobId;

use crate::blackout::DEFAULT_DATA_PREFIX_48;
use crate::proxy_tier::{IngressDirectory, RequestContext};
use crate::service_router::{VariantRoutingSource, VariantRule};

use super::super::config::{ApiClientConfig, ApiIngressDirectoryConfig};
use super::super::directory::ApiIngressDirectory;
use super::super::parsers::parse_ingress_lookup;
use super::super::types::{ApiClientError, ApiIngressTarget};
use super::*;

fn multi_variant_lookup_json(
    directory_version: u64,
    llama_port: u16,
    include_qwen: bool,
) -> String {
    let qwen_entry = if include_qwen {
        r#",{
                "variant": "qwen-32b",
                "target": {
                    "service_id": "svc-llm--qwen-32b",
                    "tenant_id": 42,
                    "balancing_policy": "round_robin",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        {
                            "job_id": "job-000g00000000000c",
                            "endpoint": "127.0.0.1:9102",
                            "state": "ready"
                        }
                    ]
                }
            }"#
    } else {
        ""
    };

    format!(
        r#"{{
            "routable": true,
            "hostname": "llm.apps.rvisor.local",
            "directory_epoch": "0123456789abcdef",
            "directory_version": {directory_version},
            "tenant_id": 42,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "svc-llm",
                "tenant_id": 42,
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": [],
                "default_variant": "llama-70b",
                "variant_rules": [
                    {{
                        "kind": "header_exact",
                        "header_name": "X-Model",
                        "value": "qwen-32b",
                        "variant": "qwen-32b"
                    }},
                    {{
                        "kind": "header_dispatch",
                        "header_name": "X-Rvisor-Variant"
                    }},
                    {{
                        "kind": "path_prefix",
                        "prefix": "/llama-70b",
                        "strip_prefix": true,
                        "variant": "llama-70b"
                    }}
                ],
                "variants": [
                    {{
                        "variant": "llama-70b",
                        "target": {{
                            "service_id": "svc-llm--llama-70b",
                            "tenant_id": 42,
                            "balancing_policy": "least_in_flight",
                            "scale_from_zero": true,
                            "drain_timeout_ms": 5000,
                            "replicas": [
                                {{
                                    "job_id": "job-000g00000000000a",
                                    "endpoint": "127.0.0.1:{llama_port}",
                                    "state": "ready"
                                }}
                            ]
                        }}
                    }}{qwen_entry}
                ]
            }}
        }}"#
    )
}

#[test]
fn parses_multi_variant_lookup_and_preserves_backward_compatibility() {
    let body = multi_variant_lookup_json(10, 9101, true);
    let parsed =
        parse_ingress_lookup(body.as_bytes(), 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    let ApiIngressTarget::ReplicaPool(pool) = parsed.target else {
        panic!("expected replica_pool target");
    };
    let vr = pool
        .variant_routing
        .expect("variant_routing should be parsed");
    assert_eq!(vr.default_variant.as_deref(), Some("llama-70b"));
    assert_eq!(vr.rules.len(), 3);
    assert_eq!(
        to_service_router_rule(&vr.rules[0]),
        VariantRule::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "qwen-32b".to_owned(),
            variant: "qwen-32b".to_owned(),
        }
    );
    assert_eq!(
        to_service_router_rule(&vr.rules[1]),
        VariantRule::HeaderDispatch {
            header_name: "X-Rvisor-Variant".to_owned(),
        }
    );
    assert_eq!(
        to_service_router_rule(&vr.rules[2]),
        VariantRule::PathPrefix {
            prefix: "/llama-70b".to_owned(),
            strip_prefix: true,
            variant: "llama-70b".to_owned(),
        }
    );
    assert_eq!(vr.variants.len(), 2);
    assert_eq!(vr.variants[0].variant, "llama-70b");
    assert_eq!(vr.variants[0].target.service_id, "svc-llm--llama-70b");
    assert_eq!(vr.variants[1].variant, "qwen-32b");
    assert_eq!(vr.variants[1].target.service_id, "svc-llm--qwen-32b");

    // Backward-compatible payload with no variant fields yields variant_routing: None.
    let legacy = br#"{
        "routable": true,
        "hostname": "plain.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 1,
        "tenant_id": 42,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "ownership_state": "platform_wildcard",
        "target": {
            "kind": "replica_pool",
            "service_id": "svc-plain",
            "tenant_id": 42,
            "balancing_policy": "round_robin",
            "scale_from_zero": false,
            "drain_timeout_ms": 5000,
            "replicas": []
        }
    }"#;
    let parsed_legacy =
        parse_ingress_lookup(legacy, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    let ApiIngressTarget::ReplicaPool(plain) = parsed_legacy.target else {
        panic!("expected replica_pool");
    };
    assert!(plain.variant_routing.is_none());
}

#[test]
fn rejects_invalid_variant_rules_duplicate_names_and_cross_tenant_variants() {
    let wrap = |extra: &str| {
        format!(
            r#"{{
                "routable": true,
                "hostname": "bad.apps.rvisor.local",
                "directory_epoch": "0123456789abcdef",
                "directory_version": 2,
                "tenant_id": 42,
                "domain_kind": "platform_wildcard",
                "exposure_mode": "shared_proxy",
                "ownership_state": "platform_wildcard",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-bad",
                    "tenant_id": 42,
                    "balancing_policy": "round_robin",
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [],
                    {extra}
                }}
            }}"#
        )
    };

    for bad in [
        r#""variant_rules": [{"kind": "unknown_kind"}]"#,
        r#""variant_rules": [{"kind": "path_prefix", "prefix": "no-slash", "variant": "v1"}]"#,
        r#""variant_rules": [{"kind": "path_prefix", "prefix": "/a/../b", "variant": "v1"}]"#,
        r#""variant_rules": [{"kind": "header_dispatch", "header_name": "bad header"}]"#,
        r#""default_variant": "bad space""#,
        r#""variants": [
            {"variant": "dup", "target": {"service_id": "s1", "tenant_id": 42, "balancing_policy": "round_robin", "replicas": []}},
            {"variant": "dup", "target": {"service_id": "s2", "tenant_id": 42, "balancing_policy": "round_robin", "replicas": []}}
        ]"#,
        r#""variants": [
            {"variant": "evil", "target": {"service_id": "s-evil", "tenant_id": 99, "balancing_policy": "round_robin", "replicas": []}}
        ]"#,
    ] {
        let raw = wrap(bad);
        assert!(
            matches!(
                parse_ingress_lookup(raw.as_bytes(), 30_000, 30_000, DEFAULT_DATA_PREFIX_48),
                Err(ApiClientError::InvalidResponse(_))
            ),
            "expected InvalidResponse for `{bad}`"
        );
    }
}

#[test]
fn directory_reconciles_variant_pools_in_place_preserving_in_flight_leases() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));

    let lookup_v1 = parse_ingress_lookup(
        multi_variant_lookup_json(10, 9101, true).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v1)
        .expect("apply v1");

    let vr1 = dir
        .variant_routing_for_service("svc-llm")
        .expect("variant routing present");
    assert_eq!(vr1.default_variant.as_deref(), Some("llama-70b"));
    assert_eq!(vr1.variants.len(), 2);

    let llama_pool_1 = dir
        .get_service_pool("svc-llm--llama-70b")
        .expect("llama pool registered");
    assert!(Arc::ptr_eq(
        &llama_pool_1,
        vr1.variants.get("llama-70b").unwrap()
    ));
    assert_eq!(
        dir.hostnames_for_service("svc-llm--llama-70b"),
        vec!["llm.apps.rvisor.local".to_owned()]
    );

    // Acquire an active InFlightLease on llama-70b's replica BEFORE refreshing.
    let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse::<SocketAddr>().unwrap());
    let lease = llama_pool_1
        .acquire_replica(&ctx)
        .expect("acquire llama replica");
    assert_eq!(lease.replica_id(), JobId::new(1, 10));
    assert_eq!(llama_pool_1.total_in_flight(), 1);

    // Apply v2 with the same llama replica endpoint and qwen removed.
    let lookup_v2 = parse_ingress_lookup(
        multi_variant_lookup_json(11, 9101, false).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v2)
        .expect("apply v2");

    let vr2 = dir
        .variant_routing_for_service("svc-llm")
        .expect("variant routing still present");
    assert_eq!(vr2.variants.len(), 1);
    let llama_pool_2 = vr2.variants.get("llama-70b").unwrap();

    // Same Arc<ServicePool> and active InFlightLease counter preserved!
    assert!(Arc::ptr_eq(&llama_pool_1, llama_pool_2));
    assert_eq!(llama_pool_2.total_in_flight(), 1);

    drop(lease);
    assert_eq!(llama_pool_2.total_in_flight(), 0);
}

#[test]
fn directory_does_not_downgrade_variant_pool_with_newer_applied_version() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));

    // First, apply a direct v20 lookup for `svc-llm--llama-70b` with port 9200.
    let newer_job = JobId::new(1, 99);
    let newer_direct_json = format!(
        r#"{{
        "routable": true,
        "hostname": "llama-direct.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 20,
        "tenant_id": 42,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "ownership_state": "platform_wildcard",
        "target": {{
            "kind": "replica_pool",
            "service_id": "svc-llm--llama-70b",
            "tenant_id": 42,
            "balancing_policy": "round_robin",
            "scale_from_zero": false,
            "replicas": [
                {{ "job_id": "{newer_job}", "endpoint": "127.0.0.1:9200", "state": "ready" }}
            ]
        }}
    }}"#
    );
    let newer_direct = parse_ingress_lookup(
        newer_direct_json.as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llama-direct.apps.rvisor.local", newer_direct)
        .expect("apply direct v20");

    // Now apply an older v15 parent lookup naming `svc-llm--llama-70b` with stale port 9101.
    let older_parent = parse_ingress_lookup(
        multi_variant_lookup_json(15, 9101, true).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", older_parent)
        .expect("apply parent v15");

    // Variant pool must retain its newer v20 replica (job 1-99 on port 9200) and NOT be downgraded!
    let vr = dir
        .variant_routing_for_service("svc-llm")
        .expect("variant routing present");
    let llama_pool = vr.variants.get("llama-70b").expect("llama variant present");
    let snap = llama_pool.replica_snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].0, JobId::new(1, 99));
    let ctx = RequestContext::from_client_addr("127.0.0.1:40001".parse::<SocketAddr>().unwrap());
    let lease = llama_pool.acquire_replica(&ctx).expect("acquire replica");
    assert_eq!(lease.replica_id(), JobId::new(1, 99));
    assert_eq!(
        lease.addr(),
        "127.0.0.1:9200".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn directory_variant_routing_source_tracks_generation_on_insert_update_remove_and_epoch_restart() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));

    let gen0 = VariantRoutingSource::variant_routing_gen(&dir);
    assert_eq!(gen0, 1);
    assert!(VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm").is_none());

    // 1. Insert multi-variant config -> generation bumps.
    let lookup_v1 = parse_ingress_lookup(
        multi_variant_lookup_json(10, 9101, true).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v1)
        .expect("apply v1");
    let gen1 = VariantRoutingSource::variant_routing_gen(&dir);
    assert!(gen1 > gen0, "insert must bump variant_routing_gen");
    let vr1 = VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm")
        .expect("variant routing present after v1");
    assert_eq!(vr1.variants.len(), 2);

    // 2. Update multi-variant config -> generation bumps again.
    let lookup_v2 = parse_ingress_lookup(
        multi_variant_lookup_json(11, 9101, false).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v2)
        .expect("apply v2");
    let gen2 = VariantRoutingSource::variant_routing_gen(&dir);
    assert!(gen2 > gen1, "update must bump variant_routing_gen");
    let vr2 = VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm")
        .expect("variant routing present after v2");
    assert_eq!(vr2.variants.len(), 1);

    // 3. Remove variant_routing (plain replica_pool lookup) -> clears config and bumps gen.
    let plain_v3 = br#"{
        "routable": true,
        "hostname": "llm.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 12,
        "tenant_id": 42,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "ownership_state": "platform_wildcard",
        "target": {
            "kind": "replica_pool",
            "service_id": "svc-llm",
            "tenant_id": 42,
            "balancing_policy": "round_robin",
            "scale_from_zero": false,
            "drain_timeout_ms": 5000,
            "replicas": []
        }
    }"#;
    let lookup_v3 = parse_ingress_lookup(plain_v3, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v3)
        .expect("apply v3");
    let gen3 = VariantRoutingSource::variant_routing_gen(&dir);
    assert!(gen3 > gen2, "removal must bump variant_routing_gen");
    assert!(VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm").is_none());

    // 4. Re-insert, then trigger directory_epoch restart -> clears variant_routing and bumps gen.
    let lookup_v4 = parse_ingress_lookup(
        multi_variant_lookup_json(13, 9101, true).as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("llm.apps.rvisor.local", lookup_v4)
        .expect("apply v4");
    let gen4 = VariantRoutingSource::variant_routing_gen(&dir);
    assert!(gen4 > gen3);
    assert!(VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm").is_some());

    let restarted = dir.observe_directory_version(0xfedc_ba98_7654_3210, 1);
    assert!(restarted, "new epoch must report restart");
    let gen5 = VariantRoutingSource::variant_routing_gen(&dir);
    assert!(gen5 > gen4, "epoch restart must bump variant_routing_gen");
    assert!(
        VariantRoutingSource::variant_routing_for_service(&dir, "svc-llm").is_none(),
        "epoch restart must clear stale variant_routing_by_service"
    );
}
