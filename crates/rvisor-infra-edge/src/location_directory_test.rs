use std::sync::{Arc, Mutex};

use rvisor_protocol::PlacementEpoch;

use super::*;

fn sample_location(id: JobId, epoch: u64) -> SandboxLocation {
    SandboxLocation {
        job_id: id,
        worker_id: 1,
        worker_addr: "127.0.0.1:4000".parse().unwrap(),
        epoch: PlacementEpoch(epoch),
        network_id: 1,
        region_id: 1,
    }
}

#[test]
fn out_of_order_instant_timestamps_do_not_panic() {
    let cfg = LocationDirectoryConfig::default();
    let earlier = Instant::now();
    let later = earlier + Duration::from_secs(10);
    let id = JobId::new(1, 7);

    let loc = sample_location(id, 1);

    let positive = Entry {
        location: Some(loc),
        observed: later,
        pause: Some((later, cfg.error_backoff)),
    };
    // `earlier < later`: saturating_duration_since returns Duration::ZERO instead of panicking.
    assert!(positive.paused(earlier));
    assert_eq!(positive.keep_rank(earlier, &cfg), 2);

    let negative = Entry {
        location: None,
        observed: later,
        pause: Some((later, cfg.negative_ttl)),
    };
    assert!(negative.paused(earlier));
    assert_eq!(negative.keep_rank(earlier, &cfg), 1);

    // Also verify lookup path when clock moves backward relative to a cached entry.
    let dir = ApiLocationDirectory::with_clock(
        ApiClientConfig::new("127.0.0.1:1".parse().unwrap()),
        cfg,
        move || earlier,
    )
    .unwrap();
    {
        let mut state = dir.shared.state.lock().unwrap();
        state.entries.insert(id, positive);
    }
    assert!(matches!(dir.lookup_location(id), LookupResult::Found(_)));
}

#[test]
fn cache_hit_stale_hit_ttl_expiry_and_negative_backoff_pause() {
    let base = Instant::now();
    let clock = Arc::new(Mutex::new(base));
    let clock_fn = Arc::clone(&clock);
    let cfg = LocationDirectoryConfig {
        refresh_after: Duration::from_secs(5),
        positive_ttl: Duration::from_secs(10),
        max_stale: Duration::from_secs(20),
        negative_ttl: Duration::from_secs(3),
        error_backoff: Duration::from_secs(2),
        max_entries: 16,
        max_pending: 16,
        fetch_threads: 1,
    };

    let dir = ApiLocationDirectory::with_clock(
        ApiClientConfig::new("127.0.0.1:1".parse().unwrap()),
        cfg.clone(),
        move || *clock_fn.lock().unwrap(),
    )
    .unwrap();

    let id_pos = JobId::new(1, 10);
    let id_neg = JobId::new(1, 11);
    let loc = sample_location(id_pos, 5);

    {
        let mut st = dir.shared.state.lock().unwrap();
        st.entries.insert(
            id_pos,
            Entry {
                location: Some(loc.clone()),
                observed: base,
                pause: None,
            },
        );
        st.entries.insert(
            id_neg,
            Entry {
                location: None,
                observed: base,
                pause: Some((base, cfg.negative_ttl)),
            },
        );
    }

    // Fresh hit (< refresh_after): returns Found, does not queue fetch.
    assert_eq!(
        dir.lookup_location(id_pos),
        LookupResult::Found(loc.clone())
    );
    assert_eq!(dir.stats().hits, 1);
    assert_eq!(dir.stats().stale_hits, 0);

    // Negative cache active (< negative_ttl): paused() is true, returns NotFound without fetching.
    assert!(
        dir.shared.state.lock().unwrap().entries[&id_neg].paused(base + Duration::from_secs(1))
    );
    assert_eq!(dir.lookup_location(id_neg), LookupResult::NotFound);
    assert_eq!(dir.stats().negative_answers, 1);

    // Advance past positive_ttl (12s < max_stale 20s): serves stale hit.
    *clock.lock().unwrap() = base + Duration::from_secs(12);
    assert_eq!(dir.lookup_location(id_pos), LookupResult::Found(loc));
    assert_eq!(dir.stats().stale_hits, 1);

    // Negative cache expired (12s >= negative_ttl 3s): paused() is false.
    assert!(
        !dir.shared.state.lock().unwrap().entries[&id_neg].paused(base + Duration::from_secs(12))
    );

    // Advance past max_stale (25s >= 20s): positive entry expired, lookup returns Pending.
    *clock.lock().unwrap() = base + Duration::from_secs(25);
    let id_exp = JobId::new(1, 12);
    {
        let mut st = dir.shared.state.lock().unwrap();
        st.entries.insert(
            id_exp,
            Entry {
                location: Some(sample_location(id_exp, 1)),
                observed: base,
                pause: None,
            },
        );
    }
    assert_eq!(dir.lookup_location(id_exp), LookupResult::Pending);
}

#[test]
fn invalidate_discards_stale_inflight_fetch_and_capacity_evicts_by_keep_rank() {
    let cfg = LocationDirectoryConfig {
        refresh_after: Duration::from_secs(5),
        positive_ttl: Duration::from_secs(10),
        max_stale: Duration::from_secs(20),
        negative_ttl: Duration::from_secs(5),
        error_backoff: Duration::from_secs(5),
        max_entries: 3,
        max_pending: 16,
        fetch_threads: 1,
    };
    let t0 = Instant::now();
    let mut state = State::default();

    // 1. Invalidate while a fetch is in flight marks it Stage::Discard so completion is dropped.
    let id_inflight = JobId::new(1, 50);
    state.pending.insert(
        id_inflight,
        Pending {
            stage: Stage::Fetching,
            socket: None,
        },
    );
    state.entries.insert(
        id_inflight,
        Entry {
            location: Some(sample_location(id_inflight, 1)),
            observed: t0,
            pause: None,
        },
    );
    state.invalidate(id_inflight);
    assert!(!state.entries.contains_key(&id_inflight));
    assert!(state.pending[&id_inflight].stage == Stage::Discard);

    // Completing the discarded fetch must NOT repopulate the cache.
    state.complete(
        id_inflight,
        Ok(Some(sample_location(id_inflight, 2))),
        t0,
        &cfg,
    );
    assert!(!state.entries.contains_key(&id_inflight));
    assert_eq!(state.stats.fetches_ok, 1);

    // 2. Capacity eviction priority (keep_rank):
    //    rank 0 (expired) < rank 1 (paused negative/error) < rank 2 (live positive).
    let id_expired = JobId::new(1, 1);
    let id_paused_neg = JobId::new(1, 2);
    let id_live_pos = JobId::new(1, 3);
    let t_now = t0 + Duration::from_secs(30);

    state.entries.insert(
        id_expired,
        Entry {
            location: Some(sample_location(id_expired, 1)),
            observed: t0, // age 30s >= max_stale 20s -> rank 0
            pause: None,
        },
    );
    state.entries.insert(
        id_paused_neg,
        Entry {
            location: None,
            observed: t_now - Duration::from_secs(1),
            pause: Some((t_now - Duration::from_secs(1), cfg.negative_ttl)), // paused -> rank 1
        },
    );
    state.entries.insert(
        id_live_pos,
        Entry {
            location: Some(sample_location(id_live_pos, 1)),
            observed: t_now - Duration::from_secs(2), // live -> rank 2
            pause: None,
        },
    );

    assert_eq!(state.entries[&id_expired].keep_rank(t_now, &cfg), 0);
    assert_eq!(state.entries[&id_paused_neg].keep_rank(t_now, &cfg), 1);
    assert_eq!(state.entries[&id_live_pos].keep_rank(t_now, &cfg), 2);

    // Inserting 4th entry evicts rank 0 (id_expired) first.
    let id_new_1 = JobId::new(1, 4);
    state.pending.insert(
        id_new_1,
        Pending {
            stage: Stage::Fetching,
            socket: None,
        },
    );
    state.complete(
        id_new_1,
        Ok(Some(sample_location(id_new_1, 1))),
        t_now,
        &cfg,
    );
    assert!(!state.entries.contains_key(&id_expired));
    assert!(state.entries.contains_key(&id_paused_neg));
    assert!(state.entries.contains_key(&id_live_pos));
    assert!(state.entries.contains_key(&id_new_1));

    // Inserting 5th entry evicts rank 1 (id_paused_neg) before rank 2 (live positives).
    let id_new_2 = JobId::new(1, 5);
    state.pending.insert(
        id_new_2,
        Pending {
            stage: Stage::Fetching,
            socket: None,
        },
    );
    state.complete(
        id_new_2,
        Ok(Some(sample_location(id_new_2, 1))),
        t_now,
        &cfg,
    );
    assert!(!state.entries.contains_key(&id_paused_neg));
    assert!(state.entries.contains_key(&id_live_pos));
    assert!(state.entries.contains_key(&id_new_1));
    assert!(state.entries.contains_key(&id_new_2));
}
