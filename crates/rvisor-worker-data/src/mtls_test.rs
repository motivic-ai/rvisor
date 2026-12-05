use super::*;
use crate::upstream::UpstreamEndpoint;
use rvisor_infra_svid::service::ServicePemBootstrap;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, SvidId,
    TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
};
use std::time::Instant;

#[test]
fn zero_reload_interval_disables_the_periodic_reload() {
    assert_eq!(reload_interval(0), None);
    assert_eq!(reload_interval(1), Some(Duration::from_millis(1)));
    assert_eq!(
        reload_interval(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        Some(Duration::from_millis(5_000))
    );
}

#[test]
fn reload_hook_evicts_pool_only_on_swapped_and_tracks_periodic_errors() {
    let relay =
        SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp("127.0.0.1:1".into())])
            .expect("relay");
    let id = SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
    let err = PemSvidError::ReloadFailed("bad pem".into());
    let mut last_err = None;

    // Unchanged does not evict.
    handle_reload_event(
        &relay,
        &mut last_err,
        PemReloadTrigger::Interval,
        Ok(&PemReloadOutcome::Unchanged),
    );
    assert_eq!(relay.pool_epoch(), 0);
    assert!(last_err.is_none());

    // Interval error does not evict and records error for deduplication.
    handle_reload_event(&relay, &mut last_err, PemReloadTrigger::Interval, Err(&err));
    assert_eq!(relay.pool_epoch(), 0);
    assert_eq!(last_err.as_deref(), Some(err.to_string().as_str()));

    // SIGHUP error does not evict.
    handle_reload_event(&relay, &mut last_err, PemReloadTrigger::Sighup, Err(&err));
    assert_eq!(relay.pool_epoch(), 0);

    // Unchanged clears recorded periodic error without evicting.
    handle_reload_event(
        &relay,
        &mut last_err,
        PemReloadTrigger::Interval,
        Ok(&PemReloadOutcome::Unchanged),
    );
    assert_eq!(relay.pool_epoch(), 0);
    assert!(last_err.is_none());

    // Swapped (Interval and SIGHUP) evicts and clears recorded periodic error.
    last_err = Some("stale".into());
    handle_reload_event(
        &relay,
        &mut last_err,
        PemReloadTrigger::Interval,
        Ok(&PemReloadOutcome::Swapped(id.clone())),
    );
    assert_eq!(relay.pool_epoch(), 1);
    assert!(last_err.is_none());

    last_err = Some("stale".into());
    handle_reload_event(
        &relay,
        &mut last_err,
        PemReloadTrigger::Sighup,
        Ok(&PemReloadOutcome::Swapped(id)),
    );
    assert_eq!(relay.pool_epoch(), 2);
    assert!(last_err.is_none());
}

#[test]
fn spawn_tls_reloader_joins_promptly_on_drop() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-worker-data-mtls-reloader-")
        .tempdir()
        .expect("tempdir");
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        "rvisor.test",
        now - 10_000,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let svid_id = SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
    let leaf = authority
        .issue_leaf(&svid_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue_leaf");
    let paths = SvidPemPaths::new(
        dir.path().join("worker.crt.pem"),
        dir.path().join("worker.key.pem"),
        dir.path().join("ca.pem"),
        "rvisor.test",
    );
    write_svid_pem_files(&paths, &leaf, &authority.trust_bundle_store().current())
        .expect("write_svid_pem_files");

    let loaded =
        ServicePemBootstrap::load_from_paths(paths, "rvisor.test", "").expect("load_from_paths");
    let relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp("127.0.0.1:1".into())])
            .expect("relay"),
    );

    let handle = spawn_tls_reloader(loaded.reloader(), relay, 60_000).expect("spawn_tls_reloader");
    let start = Instant::now();
    drop(handle);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "reloader handle drop took {elapsed:?}, expected prompt wakeup (< 1s)"
    );
}
