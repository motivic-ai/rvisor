use std::sync::Arc;

use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Uri};

use crate::proxy_tier::{BalancingPolicy, ServicePool};

use super::*;

fn make_pool(service_id: &str, tenant_id: u64) -> Arc<ServicePool> {
    Arc::new(ServicePool::new(
        service_id.to_owned(),
        tenant_id,
        BalancingPolicy::RoundRobin,
        true,
    ))
}

#[test]
fn header_exact_dispatch_and_duplicate_fail_closed() {
    let primary = make_pool("svc-primary", 42);
    let llama = make_pool("svc-llm--llama-70b", 42);
    let qwen = make_pool("svc-llm--qwen-32b", 42);

    let cfg = VariantRoutingConfig::new()
        .with_rule(VariantRule::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "llama-70b".to_owned(),
            variant: "llama-70b".to_owned(),
        })
        .with_rule(VariantRule::HeaderDispatch {
            header_name: "X-Rvisor-Variant".to_owned(),
        })
        .with_variant("llama-70b", Arc::clone(&llama))
        .with_variant("qwen-32b", Arc::clone(&qwen))
        .with_default_variant("qwen-32b");

    let state = VariantRouterState::from_config(&cfg, 42).expect("valid config");
    let uri: Uri = "/v1/chat".parse().unwrap();

    // HeaderExact match (case-insensitive header name, trimmed value).
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-model"),
        HeaderValue::from_static("  llama-70b  "),
    );
    let res = state
        .resolve(&headers, &uri, &primary)
        .expect("match exact");
    assert!(Arc::ptr_eq(&res.pool, &llama));
    assert!(res.rewritten_uri.is_none());

    // HeaderExact duplicate fails closed with AmbiguousHeader (400).
    headers.append(
        HeaderName::from_static("x-model"),
        HeaderValue::from_static("llama-70b"),
    );
    assert_eq!(
        state.resolve(&headers, &uri, &primary).err(),
        Some(VariantResolveError::AmbiguousHeader)
    );

    // HeaderDispatch match.
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-rvisor-variant"),
        HeaderValue::from_static("qwen-32b"),
    );
    let res = state
        .resolve(&headers, &uri, &primary)
        .expect("match dispatch");
    assert!(Arc::ptr_eq(&res.pool, &qwen));

    // HeaderDispatch unknown variant MUST return 404 (not fall back to default_variant!).
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-rvisor-variant"),
        HeaderValue::from_static("does-not-exist"),
    );
    assert_eq!(
        state.resolve(&headers, &uri, &primary).err(),
        Some(VariantResolveError::UnknownVariant)
    );

    // HeaderDispatch duplicate fails closed with AmbiguousHeader (400).
    let mut headers = HeaderMap::new();
    headers.append(
        HeaderName::from_static("x-rvisor-variant"),
        HeaderValue::from_static("llama-70b"),
    );
    headers.append(
        HeaderName::from_static("x-rvisor-variant"),
        HeaderValue::from_static("qwen-32b"),
    );
    assert_eq!(
        state.resolve(&headers, &uri, &primary).err(),
        Some(VariantResolveError::AmbiguousHeader)
    );

    // Absent headers fall through to default_variant.
    let res = state
        .resolve(&HeaderMap::new(), &uri, &primary)
        .expect("default variant");
    assert!(Arc::ptr_eq(&res.pool, &qwen));
}

#[test]
fn path_prefix_strip_boundary_query_and_double_slash_rejection() {
    let primary = make_pool("svc-primary", 7);
    let llama = make_pool("svc-llm--llama-70b", 7);
    let raw = make_pool("svc-llm--raw", 7);
    let root = make_pool("svc-llm--root", 7);

    let cfg = VariantRoutingConfig::new()
        .with_rule(VariantRule::PathPrefix {
            prefix: "/llama-70b/".to_owned(), // trailing slash normalized
            strip_prefix: true,
            variant: "llama-70b".to_owned(),
        })
        .with_rule(VariantRule::PathPrefix {
            prefix: "/raw".to_owned(),
            strip_prefix: false,
            variant: "raw".to_owned(),
        })
        .with_variant("llama-70b", Arc::clone(&llama))
        .with_variant("raw", Arc::clone(&raw))
        .with_variant("root", Arc::clone(&root));

    let state = VariantRouterState::from_config(&cfg, 7).expect("valid config");
    let empty = HeaderMap::new();

    // Strip prefix + preserve query string.
    let res = state
        .resolve(
            &empty,
            &"/llama-70b/v1/chat?stream=true".parse().unwrap(),
            &primary,
        )
        .expect("match");
    assert!(Arc::ptr_eq(&res.pool, &llama));
    assert_eq!(
        res.rewritten_uri.as_ref().map(Uri::to_string).as_deref(),
        Some("/v1/chat?stream=true")
    );

    // Exact prefix -> "/".
    let res = state
        .resolve(&empty, &"/llama-70b".parse().unwrap(), &primary)
        .expect("match exact prefix");
    assert_eq!(
        res.rewritten_uri.as_ref().map(Uri::to_string).as_deref(),
        Some("/")
    );

    // Exact prefix with query -> "/?foo=bar".
    let res = state
        .resolve(&empty, &"/llama-70b?foo=bar".parse().unwrap(), &primary)
        .expect("match prefix with query");
    assert_eq!(
        res.rewritten_uri.as_ref().map(Uri::to_string).as_deref(),
        Some("/?foo=bar")
    );

    // HTTP/2 full URI preserves scheme + authority when stripping.
    let res = state
        .resolve(
            &empty,
            &"https://llm.apps.rvisor.test/llama-70b/v1/models?all=1"
                .parse()
                .unwrap(),
            &primary,
        )
        .expect("h2 uri");
    assert_eq!(
        res.rewritten_uri.as_ref().map(Uri::to_string).as_deref(),
        Some("https://llm.apps.rvisor.test/v1/models?all=1")
    );

    // Double-slash after prefix MUST be rejected (prevents scheme-relative confusion).
    assert_eq!(
        state
            .resolve(&empty, &"/llama-70b//evil.com/x".parse().unwrap(), &primary)
            .err(),
        Some(VariantResolveError::InvalidRewrittenUri)
    );

    // Segment boundary: "/llama-70b2/v1/chat" MUST NOT match "/llama-70b".
    assert_eq!(
        state
            .resolve(&empty, &"/llama-70b2/v1/chat".parse().unwrap(), &primary)
            .err(),
        Some(VariantResolveError::UnknownVariant)
    );

    // strip_prefix == false preserves original URI.
    let res = state
        .resolve(&empty, &"/raw/v1/completions".parse().unwrap(), &primary)
        .expect("raw match");
    assert!(Arc::ptr_eq(&res.pool, &raw));
    assert!(res.rewritten_uri.is_none());

    // Prefix "/" matches any path and strip_prefix is a no-op.
    state
        .set_rules(
            vec![VariantRule::PathPrefix {
                prefix: "/".to_owned(),
                strip_prefix: true,
                variant: "root".to_owned(),
            }],
            None,
        )
        .expect("set root rule");
    let res = state
        .resolve(&empty, &"/anything/here?x=1".parse().unwrap(), &primary)
        .expect("root match");
    assert!(Arc::ptr_eq(&res.pool, &root));
    assert!(res.rewritten_uri.is_none());
}

#[test]
fn fallback_to_primary_pool_and_validation_errors() {
    let primary = make_pool("svc-primary", 10);
    let v1 = make_pool("svc-v1", 10);

    // Default fallback_to_primary_pool == false fails closed with UnknownVariant.
    let cfg_closed = VariantRoutingConfig::new().with_variant("v1", Arc::clone(&v1));
    let state_closed = VariantRouterState::from_config(&cfg_closed, 10).unwrap();
    assert_eq!(
        state_closed
            .resolve(&HeaderMap::new(), &"/x".parse().unwrap(), &primary)
            .err(),
        Some(VariantResolveError::UnknownVariant)
    );

    // fallback_to_primary_pool == true routes unmatched requests to primary pool.
    let cfg_fb = VariantRoutingConfig::new()
        .with_variant("v1", Arc::clone(&v1))
        .with_fallback_to_primary(true);
    let state_fb = VariantRouterState::from_config(&cfg_fb, 10).unwrap();
    let res = state_fb
        .resolve(&HeaderMap::new(), &"/x".parse().unwrap(), &primary)
        .expect("primary fallback");
    assert!(Arc::ptr_eq(&res.pool, &primary));
    assert!(res.counters.is_none());

    // Cross-tenant pool rejected fail-closed.
    let other_tenant = make_pool("svc-other", 99);
    let bad_tenant = VariantRoutingConfig::new().with_variant("evil", other_tenant);
    assert!(bad_tenant.validate(10).is_err());

    // Invalid variant names rejected.
    for bad_name in ["", "has space", "bad\nname", "bad\rname", "tab\there"] {
        let cfg = VariantRoutingConfig::new().with_variant(bad_name, Arc::clone(&v1));
        assert!(
            cfg.validate(10).is_err(),
            "expected error for `{bad_name:?}`"
        );
    }

    // Invalid header names rejected.
    for bad_hdr in ["", "bad header", "X-Bad\r\n"] {
        let cfg = VariantRoutingConfig::new().with_rule(VariantRule::HeaderDispatch {
            header_name: bad_hdr.to_owned(),
        });
        assert!(
            cfg.validate(10).is_err(),
            "expected error for `{bad_hdr:?}`"
        );
    }

    // Invalid path prefixes rejected.
    for bad_prefix in [
        "",
        "no-leading-slash",
        "/has?query",
        "/has#frag",
        "/has/../dotdot",
        "/double//slash",
        "/has space",
    ] {
        let cfg = VariantRoutingConfig::new().with_rule(VariantRule::PathPrefix {
            prefix: bad_prefix.to_owned(),
            strip_prefix: true,
            variant: "v1".to_owned(),
        });
        assert!(
            cfg.validate(10).is_err(),
            "expected error for `{bad_prefix:?}`"
        );
    }
}
