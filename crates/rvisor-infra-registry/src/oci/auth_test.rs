use std::sync::Arc;

use rvisor_common::base64::encode_std;

use crate::clock::ManualClock;

use super::{
    OciAction, OciAuthError, OciTokenAuthenticator, WorkspaceTokenAuthenticator,
    WorkspaceTokenGrant, extract_bearer_token, extract_exchange_credential,
};

fn test_auth(clock: Arc<ManualClock>) -> WorkspaceTokenAuthenticator {
    let auth = WorkspaceTokenAuthenticator::new([0x42u8; 32], 300, clock);
    auth.register_workspace_token(
        "rv_ws_rw_secret",
        WorkspaceTokenGrant {
            tenant_id: 11,
            workspace_id: "ws-alpha".into(),
            allowed_repo_prefixes: vec!["acme".into()],
            can_pull: true,
            can_push: true,
        },
    );
    auth.register_workspace_token(
        "rv_ws_ro_secret",
        WorkspaceTokenGrant {
            tenant_id: 11,
            workspace_id: "ws-reader".into(),
            allowed_repo_prefixes: Vec::new(),
            can_pull: true,
            can_push: false,
        },
    );
    auth
}

#[test]
fn direct_workspace_token_and_exchange_roundtrip() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let auth = test_auth(Arc::clone(&clock));

    // Debug must never leak plaintext secrets or signing keys.
    let dbg = format!("{auth:?}");
    assert!(!dbg.contains("rv_ws_rw_secret"));
    assert!(dbg.contains("<redacted>"));

    let direct = auth
        .authenticate_bearer("rv_ws_rw_secret")
        .expect("direct workspace token");
    assert_eq!(direct.tenant_id, 11);
    assert!(direct.allows("acme/web", OciAction::Push));
    assert!(!direct.allows("other/web", OciAction::Pull));

    let issued = auth
        .exchange_workspace_token("rv_ws_rw_secret", Some("repository:acme/web:pull,push"))
        .expect("token exchange");
    assert_eq!(issued.expires_in_secs, 300);
    let from_jwt = auth
        .authenticate_bearer(&issued.token)
        .expect("signed bearer token");
    assert_eq!(from_jwt, direct);

    // Expiry enforcement.
    clock.advance(301_000);
    assert!(matches!(
        auth.authenticate_bearer(&issued.token),
        Err(OciAuthError::Unauthorized(_))
    ));
}

#[test]
fn readonly_token_and_scope_denial() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let auth = test_auth(clock);

    let err = auth
        .exchange_workspace_token("rv_ws_ro_secret", Some("repository:acme/web:push"))
        .expect_err("ro token must be denied push scope");
    assert!(matches!(err, OciAuthError::Denied(_)));

    let issued = auth
        .exchange_workspace_token("rv_ws_ro_secret", Some("repository:acme/web:pull"))
        .expect("ro token pull scope");
    let principal = auth.authenticate_bearer(&issued.token).expect("valid");
    assert!(principal.allows("acme/web", OciAction::Pull));
    assert!(!principal.allows("acme/web", OciAction::Push));
}

#[test]
fn basic_and_bearer_header_extraction() {
    let basic = format!("Basic {}", encode_std(b"rvisor:rv_ws_rw_secret"));
    assert_eq!(
        extract_exchange_credential(&basic).as_deref(),
        Some("rv_ws_rw_secret")
    );
    assert_eq!(
        extract_exchange_credential("Bearer tok123").as_deref(),
        Some("tok123")
    );
    assert_eq!(extract_bearer_token("bearer tok123"), Some("tok123"));
    assert_eq!(extract_bearer_token("Basic abc"), None);
}
