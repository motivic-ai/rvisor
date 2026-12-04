use super::*;

#[test]
fn monotonic_epoch_ttl_and_worker_departure_eviction() {
    let mut cache = LocationCache::new(10_000);
    let id = JobId::new(1, 5);
    let addr1: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:4001".parse().unwrap();

    let m1 = MESH_ID_BIT | 1;
    let e2 = LocationEntry {
        job_id: id,
        worker_id: 10,
        worker_addr: addr1,
        region_id: 1,
        epoch: PlacementEpoch(2),
        tenant_id: 7,
        environment_id: 13,
        network_id: 77,
        mesh_ids: MeshSet::new(&[m1]).unwrap(),
    };
    assert!(cache.upsert(e2, 100));

    // Stale epoch 1 must be rejected!
    let mut stale = e2;
    stale.epoch = PlacementEpoch(1);
    stale.worker_id = 99;
    assert!(!cache.upsert(stale, 105));
    assert_eq!(cache.get(id, 110).unwrap().worker_id, 10);

    // Moved to epoch 3 updates immediately and preserves tenant_id, environment_id, and mesh_ids
    assert!(cache.apply_moved(id, 20, addr2, 1, PlacementEpoch(3), 200));
    assert_eq!(cache.get(id, 250).unwrap().worker_id, 20);
    assert_eq!(cache.get(id, 250).unwrap().epoch, PlacementEpoch(3));
    assert_eq!(cache.get(id, 250).unwrap().tenant_id, e2.tenant_id);
    assert_eq!(
        cache.get(id, 250).unwrap().environment_id,
        e2.environment_id
    );
    assert_eq!(cache.get(id, 250).unwrap().mesh_ids, e2.mesh_ids);

    // Stale moved (epoch 2) rejected
    assert!(!cache.apply_moved(id, 10, addr1, 1, PlacementEpoch(2), 300));
    assert_eq!(cache.get(id, 300).unwrap().worker_id, 20);

    // TTL backstop expires after 10_000 ms
    assert!(cache.get(id, 10_200).is_none());

    // Worker departure evicts immediately even before TTL
    assert_eq!(cache.on_worker_departed(20), 1);
    assert!(cache.is_empty());
}

#[test]
fn apply_moved_updates_location_keeps_memberships_and_renews_expiry() {
    let mut cache = LocationCache::new(10_000);
    let id = JobId::new(2, 9);
    let addr1: SocketAddr = "127.0.0.1:4100".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:4101".parse().unwrap();
    let initial = LocationEntry {
        job_id: id,
        worker_id: 10,
        worker_addr: addr1,
        region_id: 1,
        epoch: PlacementEpoch(2),
        tenant_id: 7,
        environment_id: 13,
        network_id: 77,
        mesh_ids: MeshSet::new(&[MESH_ID_BIT | 11, MESH_ID_BIT | 22]).unwrap(),
    };
    assert!(cache.upsert(initial, 1_000));

    assert!(cache.apply_moved(id, 20, addr2, 2, PlacementEpoch(3), 6_000));
    let moved = cache
        .get(id, 15_999)
        .expect("entry lives one TTL from the Moved notice");
    assert_eq!(moved.worker_id, 20);
    assert_eq!(moved.worker_addr, addr2);
    assert_eq!(moved.region_id, 2);
    assert_eq!(moved.epoch, PlacementEpoch(3));
    assert_eq!(moved.tenant_id, initial.tenant_id);
    assert_eq!(moved.environment_id, initial.environment_id);
    assert_eq!(moved.network_id, initial.network_id);
    assert_eq!(moved.mesh_ids, initial.mesh_ids);
    assert!(cache.get(id, 16_000).is_none());
}

fn entry_at(job_id: JobId, worker_id: WorkerId, epoch: u64) -> LocationEntry {
    LocationEntry {
        job_id,
        worker_id,
        worker_addr: "127.0.0.1:4200".parse().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(epoch),
        tenant_id: 7,
        environment_id: 13,
        network_id: 77,
        mesh_ids: MeshSet::EMPTY,
    }
}

#[test]
fn an_expired_entry_is_absent_for_upsert_and_for_moved() {
    let mut cache = LocationCache::new(10_000);
    let id = JobId::new(2, 10);
    let addr: SocketAddr = "127.0.0.1:4201".parse().unwrap();
    assert!(cache.upsert(entry_at(id, 20, 3), 0));

    assert!(!cache.upsert(entry_at(id, 10, 2), 9_999));
    assert_eq!(cache.get(id, 9_999).unwrap().worker_id, 20);

    assert!(!cache.apply_moved(id, 30, addr, 1, PlacementEpoch(4), 10_000));
    assert!(cache.get(id, 10_000).is_none());

    assert!(cache.upsert(entry_at(id, 10, 2), 10_000));
    let held = cache.get(id, 10_001).unwrap();
    assert_eq!((held.worker_id, held.epoch), (10, PlacementEpoch(2)));

    assert!(cache.apply_moved(id, 20, addr, 1, PlacementEpoch(3), 10_002));
    assert_eq!(cache.get(id, 10_003).unwrap().worker_id, 20);
}

#[test]
fn expired_entries_are_dropped_as_new_ones_are_stored() {
    const TTL: u64 = 1_000;
    let mut cache = LocationCache::new(TTL);
    for i in 0..100_000u64 {
        assert!(cache.upsert(entry_at(JobId::new(1, i), 10, 1), i));
        assert!(
            cache.len() <= 2 * TTL as usize,
            "{} stored at {i}",
            cache.len()
        );
    }
    for i in 99_001..100_000u64 {
        assert!(cache.get(JobId::new(1, i), 100_000).is_some(), "{i}");
    }
    assert_eq!(cache.export_fresh(100_000).len(), 999);
}

#[test]
fn a_burst_stays_once_expired_until_the_mark_it_left_is_reached() {
    let mut cache = LocationCache::new(10);
    let burst = 2 * LocationCache::SWEEP_FLOOR as u64;
    for i in 0..burst {
        assert!(cache.upsert(entry_at(JobId::new(1, i), 10, 1), 0));
    }
    for _ in 0..100 {
        assert!(cache.upsert(entry_at(JobId::new(2, 0), 10, 1), 20));
    }
    assert_eq!(cache.len() as u64, burst + 1);
    assert_eq!(cache.export_fresh(20).len(), 1);

    for i in 1..burst {
        assert!(cache.upsert(entry_at(JobId::new(2, i), 10, 1), 20));
    }
    assert_eq!(cache.len() as u64, burst);
    assert_eq!(cache.export_fresh(20).len() as u64, burst);
}

#[test]
fn unexpired_entries_survive_a_sweep() {
    let mut cache = LocationCache::new(10_000);
    let n = 4 * LocationCache::SWEEP_FLOOR as u64 + 7;
    for i in 0..n {
        assert!(cache.upsert(entry_at(JobId::new(1, i), 10, 1), 5));
    }
    assert_eq!(cache.len() as u64, n);
    assert_eq!(cache.export_fresh(9_999).len() as u64, n);

    for i in n..3 * n {
        assert!(cache.upsert(entry_at(JobId::new(1, i), 10, 1), 10_005));
    }
    assert_eq!(cache.len() as u64, 2 * n);
    assert!(cache.get(JobId::new(1, 0), 10_005).is_none());
}

#[test]
fn live_entries_are_bounded_by_max_entries() {
    // Small cap: exact eviction of oldest entries while preserving the newest.
    let mut small = LocationCache::new(60_000).with_max_entries(8);
    assert_eq!(small.max_entries(), 8);
    for i in 0..20u64 {
        assert!(small.upsert(entry_at(JobId::new(1, i), 10, 1), 100));
        assert!(
            small.len() <= 8,
            "cache exceeded small cap at i={i}: {}",
            small.len()
        );
    }
    assert_eq!(small.len(), 8);
    assert!(small.get(JobId::new(1, 0), 100).is_none());
    assert!(small.get(JobId::new(1, 19), 100).is_some());

    // Larger cap: batch eviction keeps sustained live floods strictly bounded.
    let cap = 128usize;
    let mut cache = LocationCache::new(60_000).with_max_entries(cap);
    for i in 0..(cap as u64 * 4) {
        assert!(cache.upsert(entry_at(JobId::new(2, i), 10, 1), 1_000));
        assert!(
            cache.len() <= cap,
            "cache exceeded cap at i={i}: {}",
            cache.len()
        );
    }
    // Most recent entry is always retained; oldest entries were evicted.
    assert!(cache.get(JobId::new(2, 0), 1_000).is_none());
    assert!(
        cache
            .get(JobId::new(2, cap as u64 * 4 - 1), 1_000)
            .is_some()
    );
}

#[test]
fn mesh_set_validation_order_and_shared_lookup() {
    assert!(MeshSet::EMPTY.is_empty());
    assert_eq!(MeshSet::EMPTY.len(), 0);
    assert_eq!(MeshSet::EMPTY.iter().count(), 0);
    assert_eq!(MeshSet::new(&[]).unwrap(), MeshSet::EMPTY);

    let a = MESH_ID_BIT | 10;
    let b = MESH_ID_BIT | 20;
    let c = MESH_ID_BIT | 30;
    let s1 = MeshSet::new(&[c, a, b]).unwrap();
    assert!(!s1.is_empty());
    assert_eq!(s1.len(), 3);
    assert!(s1.contains(a));
    assert!(s1.contains(b));
    assert!(s1.contains(c));
    assert!(!s1.contains(MESH_ID_BIT | 40));
    assert_eq!(s1.iter().collect::<Vec<_>>(), vec![c, a, b]);

    // first_shared follows self's insertion order.
    let s2 = MeshSet::new(&[b, a]).unwrap();
    assert_eq!(s1.first_shared(&s2), Some(a));
    assert_eq!(s2.first_shared(&s1), Some(b));
    assert_eq!(s1.first_shared(&MeshSet::EMPTY), None);

    // Reject missing mesh bit.
    assert_eq!(MeshSet::new(&[42]), Err(MeshSetError::MissingMeshBit(42)));
    assert_eq!(MeshSet::new(&[a, 0]), Err(MeshSetError::MissingMeshBit(0)));

    // Reject duplicates.
    assert_eq!(MeshSet::new(&[a, b, a]), Err(MeshSetError::Duplicate(a)));

    // Exactly MAX_MESH_MEMBERSHIPS (4) succeeds; MAX_MESH_MEMBERSHIPS + 1 (5) fails.
    assert_eq!(MAX_MESH_MEMBERSHIPS, 4);
    let four: Vec<u64> = (0..MAX_MESH_MEMBERSHIPS as u64)
        .map(|i| MESH_ID_BIT | i)
        .collect();
    let full = MeshSet::new(&four).unwrap();
    assert_eq!(full.len(), MAX_MESH_MEMBERSHIPS);
    assert_eq!(full.iter().collect::<Vec<_>>(), four);

    let mut five = four;
    five.push(MESH_ID_BIT | 99);
    assert_eq!(
        MeshSet::new(&five),
        Err(MeshSetError::TooMany {
            count: 5,
            max: MAX_MESH_MEMBERSHIPS,
        })
    );
}

#[test]
fn mesh_names_validation_and_lookup() {
    let a = MESH_ID_BIT | 1;
    let b = MESH_ID_BIT | 2;
    let set_ab = MeshSet::new(&[a, b]).unwrap();

    // Valid labels are normalized to lowercase.
    assert_eq!(validate_mesh_name("Backend-1"), Ok("backend-1".to_owned()));
    assert_eq!(validate_mesh_name("a"), Ok("a".to_owned()));
    let max_label = "a".repeat(MAX_DNS_LABEL_LEN);
    assert_eq!(validate_mesh_name(&max_label), Ok(max_label));

    // Invalid labels are rejected.
    for bad in [
        "",
        &"a".repeat(MAX_DNS_LABEL_LEN + 1),
        "-lead",
        "trail-",
        "-",
        "has.dot",
        "has_underscore",
        "caf\u{00e9}",
        "with space",
    ] {
        assert!(
            validate_mesh_name(bad).is_err(),
            "expected invalid mesh name: {bad:?}"
        );
    }

    // Valid mixed named/unnamed memberships.
    let names = MeshNames::validate_for(set_ab, &[Some("Backend".into()), None]).unwrap();
    assert_eq!(names.get(0), Some("backend"));
    assert_eq!(names.get(1), None);
    assert_eq!(names.find_mesh_id(set_ab, "backend"), Some(a));
    assert_eq!(names.find_mesh_id(set_ab, "Backend"), None);
    assert_eq!(names.find_mesh_id(set_ab, "other"), None);

    // Duplicate (case-insensitive) rejected.
    assert!(
        MeshNames::validate_for(set_ab, &[Some("Backend".into()), Some("backend".into())]).is_err()
    );

    // More names than ids rejected (even trailing None).
    let set_a = MeshSet::new(&[a]).unwrap();
    assert!(
        MeshNames::validate_for(set_a, &[Some("backend".into()), Some("extra".into())]).is_err()
    );
    assert!(MeshNames::validate_for(set_a, &[Some("backend".into()), None]).is_err());
}
