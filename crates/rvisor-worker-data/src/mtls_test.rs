use super::*;
use crate::upstream::UpstreamEndpoint;
use rvisor_infra_svid::SvidId;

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
