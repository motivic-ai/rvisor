use super::*;

fn handle(index: u32) -> ConnHandle {
    ConnHandle {
        shard: 0,
        index,
        generation: 1,
    }
}

fn v4_key(a: u8, b: u8, local_port: u16, remote_port: u16) -> FlowKey {
    let lip = IpAddrBytes::v4(10, 0, 0, a);
    let rip = IpAddrBytes::v4(192, 168, 0, b);
    FlowKey::new(&lip, local_port, &rip, remote_port)
}

#[test]
fn insert_lookup_update_remove_and_clear() {
    let mut map = FlowMap::default();
    assert!(map.is_empty());
    assert_eq!(map.len(), 0);

    let k1 = v4_key(1, 2, 8080, 50001);
    let k2 = v4_key(1, 3, 8080, 50002);
    assert_eq!(map.get(&k1), None);

    map.insert(k1, handle(10));
    map.insert(k2, handle(20));
    assert_eq!(map.len(), 2);
    assert!(!map.is_empty());
    assert_eq!(map.get(&k1), Some(handle(10)));
    assert_eq!(map.get(&k2), Some(handle(20)));

    // Updating an existing key replaces its handle without changing length.
    map.insert(k1, handle(11));
    assert_eq!(map.len(), 2);
    assert_eq!(map.get(&k1), Some(handle(11)));

    assert_eq!(map.remove(&k1), Some(handle(11)));
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&k1), None);
    assert_eq!(map.remove(&k1), None);
    assert_eq!(map.get(&k2), Some(handle(20)));

    map.clear();
    assert!(map.is_empty());
    assert_eq!(map.tombstones, 0);
    assert_eq!(map.get(&k2), None);
}

#[test]
fn hash_collision_probing_and_tombstone_reuse() {
    let mut map = FlowMap::with_capacity(64);
    let mask = map.mask;

    // Find three distinct keys that land on the exact same initial bucket.
    let k1 = v4_key(1, 1, 443, 1000);
    let target_bucket = (k1.hash() as usize) & mask;
    let mut colliding = Vec::new();
    for port in 1001u16..=65535 {
        let cand = v4_key(1, 1, 443, port);
        if ((cand.hash() as usize) & mask) == target_bucket {
            colliding.push(cand);
            if colliding.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(colliding.len(), 2, "must find two colliding keys");
    let k2 = colliding[0];
    let k3 = colliding[1];

    map.insert(k1, handle(1));
    map.insert(k2, handle(2));
    assert_eq!(map.get(&k1), Some(handle(1)));
    assert_eq!(map.get(&k2), Some(handle(2)));

    // Removing k1 leaves a tombstone at `target_bucket`; k2 must remain reachable.
    assert_eq!(map.remove(&k1), Some(handle(1)));
    assert_eq!(map.tombstones, 1);
    assert_eq!(map.get(&k1), None);
    assert_eq!(map.get(&k2), Some(handle(2)));

    // Updating k2 while a tombstone precedes it must update in place without duplicating.
    map.insert(k2, handle(22));
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&k2), Some(handle(22)));

    // Inserting k3 (same bucket) must reuse the tombstone slot.
    map.insert(k3, handle(3));
    assert_eq!(map.tombstones, 0);
    assert_eq!(map.len(), 2);
    assert_eq!(map.entries[target_bucket].key, k3);
    assert_eq!(map.get(&k2), Some(handle(22)));
    assert_eq!(map.get(&k3), Some(handle(3)));
}

#[test]
fn table_grow_rehash_and_tombstone_compaction() {
    let mut map = FlowMap::with_capacity(64);
    let initial_bytes = map.allocated_bytes();

    // Insert 500 entries to force multiple table doublings.
    for i in 0..500u32 {
        let k = v4_key(
            (i % 200) as u8,
            ((i / 200) + 1) as u8,
            80,
            10_000 + i as u16,
        );
        map.insert(k, handle(i));
    }
    assert_eq!(map.len(), 500);
    assert!(map.allocated_bytes() > initial_bytes);
    assert_eq!(map.tombstones, 0);

    for i in 0..500u32 {
        let k = v4_key(
            (i % 200) as u8,
            ((i / 200) + 1) as u8,
            80,
            10_000 + i as u16,
        );
        assert_eq!(map.get(&k), Some(handle(i)));
    }

    // Churn insert + remove on a small table to trigger same-size tombstone cleanup rehash.
    let mut churn = FlowMap::with_capacity(64);
    let anchor = v4_key(9, 9, 443, 1);
    churn.insert(anchor, handle(999));
    let cap_before = churn.entries.len();
    for port in 2u16..100 {
        let k = v4_key(9, 9, 443, port);
        churn.insert(k, handle(port as u32));
        assert_eq!(churn.remove(&k), Some(handle(port as u32)));
    }
    assert_eq!(churn.entries.len(), cap_before);
    assert_eq!(churn.len(), 1);
    assert_eq!(churn.get(&anchor), Some(handle(999)));
}

#[test]
fn ipv4_and_ipv6_four_tuple_isolation() {
    let mut map = FlowMap::default();
    let v4_lip = IpAddrBytes::v4(10, 0, 0, 1);
    let v4_rip = IpAddrBytes::v4(10, 0, 0, 2);

    // IPv6 addresses whose first 4 bytes match the IPv4 octets.
    let mut v6_lbytes = [0u8; 16];
    v6_lbytes[0..4].copy_from_slice(&[10, 0, 0, 1]);
    let mut v6_rbytes = [0u8; 16];
    v6_rbytes[0..4].copy_from_slice(&[10, 0, 0, 2]);
    let v6_lip = IpAddrBytes::v6(v6_lbytes);
    let v6_rip = IpAddrBytes::v6(v6_rbytes);

    let k_v4 = FlowKey::new(&v4_lip, 443, &v4_rip, 55555);
    let k_v6 = FlowKey::new(&v6_lip, 443, &v6_rip, 55555);
    assert_ne!(k_v4, k_v6);

    map.insert(k_v4, handle(4));
    map.insert(k_v6, handle(6));
    assert_eq!(map.len(), 2);
    assert_eq!(map.get(&k_v4), Some(handle(4)));
    assert_eq!(map.get(&k_v6), Some(handle(6)));

    assert_eq!(map.remove(&k_v4), Some(handle(4)));
    assert_eq!(map.get(&k_v4), None);
    assert_eq!(map.get(&k_v6), Some(handle(6)));
}
