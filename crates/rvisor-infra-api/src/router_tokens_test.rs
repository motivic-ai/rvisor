use super::*;

#[test]
fn issue_authenticate_and_revoke_roundtrip() {
    let store = RouterTokenStore::new();
    let issued = store
        .issue(10, "web", "router-1", 1_700_000_000_000)
        .expect("issue");
    assert!(
        rvisor_common::id::validate_opaque_id(
            rvisor_common::id::ID_PREFIX_ROUTER_TOK,
            &issued.metadata.token_id
        )
        .is_ok(),
        "expected canonical router-tok-* id, got {}",
        issued.metadata.token_id
    );
    assert!(issued.token.starts_with("rvrt_router-tok-"));
    assert!(format!("{issued:?}").contains("<redacted>"));
    assert!(!format!("{issued:?}").contains(&issued.token));

    let scope = store
        .authenticate(&issued.token)
        .expect("valid token authenticates");
    assert_eq!(
        scope,
        RouterTokenScope {
            tenant_id: 10,
            service_id: "web".to_owned(),
        }
    );

    let mut tampered = issued.token.clone();
    tampered.push('0');
    assert!(store.authenticate(&tampered).is_none());
    assert!(store.authenticate("rvst_wrong_prefix.abc").is_none());
    assert!(store.authenticate("").is_none());

    assert!(!store.revoke("other-svc", &issued.metadata.token_id));
    assert!(store.revoke("web", &issued.metadata.token_id));
    assert!(store.authenticate(&issued.token).is_none());
    assert!(store.is_empty());
}

#[test]
fn per_service_cap_is_enforced_and_isolated() {
    let store = RouterTokenStore::new();
    for i in 0..MAX_ROUTER_TOKENS_PER_SERVICE {
        store.issue(1, "svc-a", format!("k{i}"), i as u64).unwrap();
    }
    assert!(matches!(
        store.issue(1, "svc-a", "overflow", 999),
        Err(RouterTokenError::TooManyTokens(_))
    ));
    // Another service or tenant is unaffected.
    assert!(store.issue(1, "svc-b", "ok", 999).is_ok());
    assert!(store.issue(2, "svc-a", "ok", 999).is_ok());

    let removed = store.revoke_all_for_service(1, "svc-a");
    assert_eq!(removed, MAX_ROUTER_TOKENS_PER_SERVICE);
    assert!(store.issue(1, "svc-a", "reissued", 1000).is_ok());
}
