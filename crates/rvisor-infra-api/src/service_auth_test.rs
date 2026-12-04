use super::*;

#[test]
fn verify_binds_tenant_scope_and_hash() {
    let store = ServiceTokenStore::new();
    let a_svc = store
        .issue(1, ServiceTokenScope::Service("web".into()), "ci")
        .unwrap();
    let a_ws = store.issue(1, ServiceTokenScope::Workspace, "").unwrap();
    assert!(store.verify(1, "web", &a_svc.token).is_some());
    assert!(store.verify(1, "api", &a_svc.token).is_none());
    assert!(store.verify(1, "api", &a_ws.token).is_some());
    assert!(store.verify(2, "web", &a_svc.token).is_none());
    assert!(store.verify(2, "web", &a_ws.token).is_none());

    let mut forged = a_svc.token.clone();
    forged.pop();
    forged.push('x');
    assert!(store.verify(1, "web", &forged).is_none());
    assert!(store.verify(1, "web", "").is_none());
    assert!(store.verify(1, "web", "rvst_.x").is_none());
    assert!(!format!("{a_svc:?}").contains(&a_svc.token));

    let v = store.version(1);
    let other = store.issue(9, ServiceTokenScope::Workspace, "").unwrap();
    assert_eq!(
        store.version(1),
        v,
        "another tenant's churn leaves tenant 1 alone"
    );
    assert!(store.revoke(
        1,
        &ServiceTokenScope::Service("web".into()),
        &a_svc.metadata.token_id
    ));
    assert!(store.version(1) > v);
    assert!(store.revoke(9, &ServiceTokenScope::Workspace, &other.metadata.token_id));
    assert_eq!(store.version(9), 0);
    assert!(store.verify(1, "web", &a_svc.token).is_none());
    assert!(!store.revoke(
        1,
        &ServiceTokenScope::Service("web".into()),
        &a_svc.metadata.token_id
    ));
    assert!(!store.revoke(2, &ServiceTokenScope::Workspace, &a_ws.metadata.token_id));
    assert!(store.verify(1, "web", &a_ws.token).is_some());
}

#[test]
fn per_tenant_cap_is_enforced_and_freed_by_revoke() {
    let store = ServiceTokenStore::new();
    let mut last = None;
    for _ in 0..MAX_SERVICE_TOKENS_PER_TENANT {
        last = Some(store.issue(7, ServiceTokenScope::Workspace, "").unwrap());
    }
    assert_eq!(
        store.issue(7, ServiceTokenScope::Workspace, ""),
        Err(ServiceAuthError::TooManyTokens(7))
    );
    assert!(store.issue(8, ServiceTokenScope::Workspace, "").is_ok());
    let last = last.unwrap();
    assert!(store.revoke(7, &ServiceTokenScope::Workspace, &last.metadata.token_id));
    let refilled = store.issue(7, ServiceTokenScope::Workspace, "").unwrap();

    // Derived tokens neither need room under the limit nor take any.
    let derived = format_service_token("tn_a_1", &"ab".repeat(32));
    store
        .set_derived_service_token(7, "tunnel-a", "tn_a_1", &derived, "tunnel")
        .unwrap();
    assert!(store.verify(7, "tunnel-a", &derived).is_some());
    assert!(store.revoke(
        7,
        &ServiceTokenScope::Workspace,
        &refilled.metadata.token_id
    ));
    assert!(store.issue(7, ServiceTokenScope::Workspace, "").is_ok());
    assert_eq!(
        store.issue(7, ServiceTokenScope::Workspace, ""),
        Err(ServiceAuthError::TooManyTokens(7))
    );
    assert_eq!(store.revoke_service(7, "tunnel-a"), 1);
    assert_eq!(
        store.issue(7, ServiceTokenScope::Workspace, ""),
        Err(ServiceAuthError::TooManyTokens(7))
    );
}

#[test]
fn snapshot_hash_matches_store_and_default_mode_follows_constant() {
    assert_eq!(
        ServiceAuthMode::default().requires_token(),
        DEFAULT_SERVICE_AUTH_REQUIRED
    );
    let store = ServiceTokenStore::new();
    let t = store
        .issue(3, ServiceTokenScope::Service("s".into()), "")
        .unwrap();
    let snap = ServiceAuthSnapshot {
        service_id: "s".into(),
        tenant_id: 3,
        auth_mode: ServiceAuthMode::BearerToken,
        tokens: store.hashes_for(3, "s"),
        token_version: store.version(3),
        directory_version: 1,
    };
    assert!(snap.verify(Some(&t.token)));
    assert!(!snap.verify(None));
    assert!(!snap.verify(Some("rvst_00.00")));
    assert!(store.hashes_for(4, "s").is_empty());
}
