use std::collections::BTreeMap;

use rvisor_common::id::{ID_PREFIX_SNAP, format_opaque_id_u64};

use crate::functions::FunctionPoolStore;

use super::json_codec::variant_rules_to_json;
use super::model::{
    ServerTemplateSpec, VariantPoolError, VariantPoolSpec, VariantRuleSpec,
    normalize_and_validate_prefix, validate_header_name, validate_variant_name,
    validate_variant_rule,
};

fn sample_snap_id(n: u64) -> String {
    format_opaque_id_u64(ID_PREFIX_SNAP, n)
}

fn sample_template(tenant_id: u64, name: &str, service_id: &str) -> ServerTemplateSpec {
    ServerTemplateSpec {
        name: name.to_owned(),
        tenant_id,
        service_id: Some(service_id.to_owned()),
        base_image: Some("registry.local/vllm:v1".to_owned()),
        base_snapshot_id: Some(sample_snap_id(10)),
        init_snapshot: true,
        default_variant: Some("llama-8b".to_owned()),
        variant_rules: vec![
            VariantRuleSpec::HeaderExact {
                header_name: "X-Model".to_owned(),
                value: "llama-70b".to_owned(),
                variant: "llama-70b".to_owned(),
            },
            VariantRuleSpec::HeaderDispatch {
                header_name: "X-Rvisor-Variant".to_owned(),
            },
            VariantRuleSpec::PathPrefix {
                prefix: "/llama-70b/".to_owned(),
                strip_prefix: true,
                variant: "llama-70b".to_owned(),
            },
        ],
        created_at_unix_ms: 0,
        updated_at_unix_ms: 0,
    }
}

fn sample_variant_pool(
    tenant_id: u64,
    template_name: &str,
    variant: &str,
    service_id: &str,
    snap_num: u64,
) -> VariantPoolSpec {
    VariantPoolSpec {
        variant: variant.to_owned(),
        template_name: template_name.to_owned(),
        tenant_id,
        service_id: service_id.to_owned(),
        init_snapshot: true,
        init_snapshot_id: Some(sample_snap_id(snap_num)),
        env: BTreeMap::from([("MODEL_ID".to_owned(), variant.to_owned())]),
        gpu_kind: Some("h100".to_owned()),
        gpu_count: 1,
        created_at_unix_ms: 0,
        updated_at_unix_ms: 0,
    }
}

#[test]
fn validates_variant_names_headers_prefixes_and_rules() {
    assert!(validate_variant_name("llama-70b").is_ok());
    assert!(validate_variant_name("v1.0_beta-2").is_ok());
    assert!(validate_variant_name("").is_err());
    assert!(validate_variant_name(&"a".repeat(65)).is_err());
    assert!(validate_variant_name("bad space").is_err());
    assert!(validate_variant_name("bad/slash").is_err());

    assert!(validate_header_name("X-Rvisor-Variant").is_ok());
    assert!(validate_header_name("").is_err());
    assert!(validate_header_name("bad header").is_err());
    assert!(validate_header_name("bad:colon").is_err());

    assert_eq!(
        normalize_and_validate_prefix("/llama-70b/").unwrap(),
        "/llama-70b"
    );
    assert_eq!(normalize_and_validate_prefix("/").unwrap(), "/");
    assert!(normalize_and_validate_prefix("no-slash").is_err());
    assert!(normalize_and_validate_prefix("/a//b").is_err());
    assert!(normalize_and_validate_prefix("/a/../b").is_err());
    assert!(normalize_and_validate_prefix("/a?q=1").is_err());

    assert!(
        validate_variant_rule(&VariantRuleSpec::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "bad\r\nvalue".to_owned(),
            variant: "v1".to_owned(),
        })
        .is_err()
    );
    assert!(
        validate_variant_rule(&VariantRuleSpec::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "   ".to_owned(),
            variant: "v1".to_owned(),
        })
        .is_err()
    );
}

#[test]
fn function_pool_store_variant_crud_service_lookup_and_tenant_isolation() {
    let store = FunctionPoolStore::new();

    let created = store
        .create_template(sample_template(10, "llm-shell", "svc-llm"))
        .expect("create template");
    assert_eq!(created.name, "llm-shell");
    // Trailing slash on path_prefix is normalized.
    assert_eq!(
        created.variant_rules[2],
        VariantRuleSpec::PathPrefix {
            prefix: "/llama-70b".to_owned(),
            strip_prefix: true,
            variant: "llama-70b".to_owned(),
        }
    );

    // Duplicate create fails with AlreadyExists.
    assert!(matches!(
        store.create_template(sample_template(10, "llm-shell", "svc-llm")),
        Err(VariantPoolError::AlreadyExists(_))
    ));

    // Another template for the same tenant cannot claim the same service_id.
    assert!(matches!(
        store.create_template(sample_template(10, "other-shell", "svc-llm")),
        Err(VariantPoolError::ServiceIdConflict { .. })
    ));

    // Tenant 20 is completely isolated and can use the same template name & service_id.
    assert!(store.get_template(20, "llm-shell").is_none());
    assert!(
        store
            .lookup_variant_routing_for_service(20, "svc-llm")
            .is_none()
    );
    store
        .create_template(sample_template(20, "llm-shell", "svc-llm"))
        .expect("tenant 20 create");

    // Attach variant pools directly into FunctionPoolRecord.variants[] on tenant 10's pool.
    let (p1, c1) = store
        .upsert_variant_pool(sample_variant_pool(
            10,
            "llm-shell",
            "llama-8b",
            "svc-llm--llama-8b",
            101,
        ))
        .expect("attach llama-8b");
    assert!(c1);
    assert_eq!(p1.service_id, "svc-llm--llama-8b");

    let (_, c2) = store
        .upsert_variant_pool(sample_variant_pool(
            10,
            "llm-shell",
            "llama-70b",
            "svc-llm--llama-70b",
            102,
        ))
        .expect("attach llama-70b");
    assert!(c2);

    // Verify single source of truth: variants live directly inside FunctionPoolRecord.variants[].
    let rec = store
        .get(10, "llm-shell")
        .expect("function pool record exists");
    assert_eq!(rec.variants.len(), 2);
    assert_eq!(rec.variants[0].variant, "llama-70b");
    assert_eq!(rec.variants[1].variant, "llama-8b");

    // Updating an existing variant pool sets created=false and preserves created_at_unix_ms.
    let (p1_upd, c1_upd) = store
        .upsert_variant_pool(sample_variant_pool(
            10,
            "llm-shell",
            "llama-8b",
            "svc-llm--llama-8b",
            103,
        ))
        .expect("update llama-8b");
    assert!(!c1_upd);
    assert_eq!(p1_upd.created_at_unix_ms, p1.created_at_unix_ms);
    assert_eq!(p1_upd.init_snapshot_id, Some(sample_snap_id(103)));

    // Lookup for tenant 10 returns both variants; tenant 20 has 0 variants attached.
    let resolved10 = store
        .lookup_variant_routing_for_service(10, "svc-llm")
        .expect("resolved tenant 10");
    assert_eq!(resolved10.default_variant.as_deref(), Some("llama-8b"));
    assert_eq!(resolved10.variants.len(), 2);
    assert_eq!(resolved10.variant_rules.len(), 3);

    let resolved20 = store
        .lookup_variant_routing_for_service(20, "svc-llm")
        .expect("resolved tenant 20");
    assert!(resolved20.variants.is_empty());

    // Delete one variant pool, then delete via FunctionPoolStore::delete (no shadow drift).
    store
        .delete_variant_pool(10, "llm-shell", "llama-70b")
        .expect("delete llama-70b");
    assert_eq!(store.list_variant_pools(10, "llm-shell").unwrap().len(), 1);
    assert!(store.delete_template(10, "llm-shell"));
    assert!(store.get(10, "llm-shell").is_none());
    assert!(
        store
            .lookup_variant_routing_for_service(10, "svc-llm")
            .is_none()
    );
    // Tenant 20's template is unaffected.
    assert!(store.get_template(20, "llm-shell").is_some());
}

#[test]
fn variant_rules_json_matches_edge_wire_schema() {
    let rules = vec![
        VariantRuleSpec::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "qwen-32b".to_owned(),
            variant: "qwen-32b".to_owned(),
        },
        VariantRuleSpec::HeaderDispatch {
            header_name: "X-Rvisor-Variant".to_owned(),
        },
        VariantRuleSpec::PathPrefix {
            prefix: "/llama-70b".to_owned(),
            strip_prefix: true,
            variant: "llama-70b".to_owned(),
        },
    ];
    let serialized = variant_rules_to_json(&rules).to_json_string();
    assert!(serialized.contains(r#""kind":"header_exact""#));
    assert!(serialized.contains(r#""header_name":"X-Model""#));
    assert!(serialized.contains(r#""value":"qwen-32b""#));
    assert!(serialized.contains(r#""variant":"qwen-32b""#));
    assert!(serialized.contains(r#""kind":"header_dispatch""#));
    assert!(serialized.contains(r#""header_name":"X-Rvisor-Variant""#));
    assert!(serialized.contains(r#""kind":"path_prefix""#));
    assert!(serialized.contains(r#""prefix":"/llama-70b""#));
    assert!(serialized.contains(r#""strip_prefix":true"#));
    assert!(serialized.contains(r#""variant":"llama-70b""#));
}

#[test]
fn plain_function_pool_does_not_shadow_server_template_variant_routing() {
    let store = FunctionPoolStore::new();

    // Plain function pool named "svc-llm" sorts BEFORE template "tpl-llm" in BTreeMap order.
    let mut plain = crate::functions::FunctionPoolRecord::new(10, "svc-llm", 1);
    plain.image = Some("registry.local/plain:v1".to_owned());
    store.create(plain).expect("create plain pool");

    // Server template named "tpl-llm" binds service_id = "svc-llm".
    store
        .create_template(sample_template(10, "tpl-llm", "svc-llm"))
        .expect("create template");
    store
        .upsert_variant_pool(sample_variant_pool(
            10,
            "tpl-llm",
            "llama-8b",
            "svc-llm--llama-8b",
            101,
        ))
        .expect("upsert variant pool");

    let resolved = store
        .lookup_variant_routing_for_service(10, "svc-llm")
        .expect("template routing must not be shadowed by plain pool");
    assert_eq!(resolved.template_name, "tpl-llm");
    assert_eq!(resolved.default_variant.as_deref(), Some("llama-8b"));
    assert_eq!(resolved.variants.len(), 1);
}
