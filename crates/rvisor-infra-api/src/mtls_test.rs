use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, now_unix_secs,
};

use super::*;

fn test_stores(td: &str, region: &str) -> (Arc<RotatingSvidStore>, TrustBundleStore) {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        td,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let id = SvidId::from_role(td, &SvidRole::api(region, "api-1")).expect("valid api svid");
    let leaf = auth.issue_leaf(&id, now - 60, 3600).expect("issue leaf");
    (
        Arc::new(RotatingSvidStore::new(&leaf).expect("resolver")),
        auth.trust_bundle_store(),
    )
}

#[test]
fn rejects_empty_and_whitespace_region_fail_closed() {
    let td = "rvisor.internal";
    let (resolver, bundle) = test_stores(td, "us-west");
    let edge_svid = SvidId::from_role(td, &SvidRole::edge("us-west", "edge-1")).unwrap();
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

    for bad_region in ["", " ", "   ", "\t\n"] {
        let cfg =
            ApiMtlsConfig::new(td, Arc::clone(&resolver), bundle.clone()).with_region(bad_region);

        assert!(
            matches!(
                cfg.peer_policy(),
                Err(ApiMtlsError::RegionMismatch { ref actual, .. }) if actual == bad_region
            ),
            "peer_policy must fail closed on region {bad_region:?}"
        );

        assert!(
            matches!(
                verify_api_peer(&edge_svid, td, Some(bad_region), &[SvidRoleKind::Edge]),
                Err(ApiMtlsError::RegionMismatch { ref actual, .. }) if actual == bad_region
            ),
            "verify_api_peer must fail closed on region {bad_region:?}"
        );

        assert!(
            matches!(
                ApiMtlsConnector::new(cfg.clone()),
                Err(ApiMtlsError::RegionMismatch { ref actual, .. }) if actual == bad_region
            ),
            "ApiMtlsConnector::new must fail closed on region {bad_region:?}"
        );

        assert!(
            matches!(
                ApiMtlsListener::bind(addr, cfg.clone()),
                Err(ApiMtlsError::RegionMismatch { ref actual, .. }) if actual == bad_region
            ),
            "ApiMtlsListener::bind must fail closed on region {bad_region:?}"
        );

        let tcp = TcpListener::bind(addr).expect("bind ephemeral");
        assert!(
            matches!(
                ApiMtlsListener::from_listener(tcp, cfg),
                Err(ApiMtlsError::RegionMismatch { ref actual, .. }) if actual == bad_region
            ),
            "ApiMtlsListener::from_listener must fail closed on region {bad_region:?}"
        );
    }
}

#[test]
fn none_region_allows_trust_domain_scoped_builders() {
    let td = "rvisor.internal";
    let (resolver, bundle) = test_stores(td, "us-west");
    let cfg = ApiMtlsConfig::new(td, resolver, bundle);

    assert!(cfg.peer_policy().is_ok());
    assert!(ApiMtlsConnector::new(cfg.clone()).is_ok());
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    assert!(ApiMtlsListener::bind(addr, cfg).is_ok());
}
