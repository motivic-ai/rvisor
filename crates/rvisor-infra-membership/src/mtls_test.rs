use super::*;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, SvidRole, TwoLoopAuthority,
};

fn test_stores() -> (Arc<RotatingSvidStore>, TrustBundleStore, SvidId) {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let svid_id =
        SvidId::from_role("rvisor.internal", &SvidRole::membership("us-west", "mem-1")).unwrap();
    let leaf = auth.issue_leaf(&svid_id, now - 60, 3600).unwrap();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
    let bundle = auth.trust_bundle_store();
    (resolver, bundle, svid_id)
}

#[test]
fn empty_and_whitespace_region_rejected_fail_closed() {
    let (resolver, bundle, svid_id) = test_stores();

    for bad_region in ["", "   ", "\t\n"] {
        let cfg = MembershipMtlsConfig::new(
            "rvisor.internal",
            bad_region,
            Arc::clone(&resolver),
            bundle.clone(),
        );

        assert!(
            matches!(
                cfg.build_acceptor(),
                Err(MembershipMtlsError::RegionMismatch { .. })
            ),
            "build_acceptor must reject empty/whitespace region {bad_region:?}"
        );
        assert!(
            matches!(
                cfg.build_raft_peer_mtls(),
                Err(MembershipMtlsError::RegionMismatch { .. })
            ),
            "build_raft_peer_mtls must reject empty/whitespace region {bad_region:?}"
        );
        assert!(
            matches!(
                MembershipMtlsListener::bind("127.0.0.1:0".parse().unwrap(), cfg),
                Err(MembershipMtlsError::RegionMismatch { .. })
            ),
            "MembershipMtlsListener::bind must reject empty/whitespace region {bad_region:?}"
        );
        assert!(
            matches!(
                MembershipMtlsConnector::new(
                    "rvisor.internal",
                    bad_region,
                    Arc::clone(&resolver),
                    bundle.clone(),
                ),
                Err(MembershipMtlsError::RegionMismatch { .. })
            ),
            "MembershipMtlsConnector::new must reject empty/whitespace region {bad_region:?}"
        );
        assert!(
            matches!(
                verify_membership_peer(
                    &svid_id,
                    "rvisor.internal",
                    bad_region,
                    &[MembershipPeerRole::Membership],
                ),
                Err(MembershipMtlsError::RegionMismatch { .. })
            ),
            "verify_membership_peer must reject empty/whitespace region {bad_region:?}"
        );
    }
}
