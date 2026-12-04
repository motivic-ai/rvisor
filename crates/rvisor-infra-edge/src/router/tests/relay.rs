use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Instant;

use ring::rand::{SecureRandom, SystemRandom};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::blackout::PeerRegistrationError;
use crate::crypto::derive_relay_subkey;
use crate::router::relay::{RELAY_SEQ_LIMIT, RelaySender, RxWindows, relay_sequence_seed};
use crate::router::*;
use crate::tunnel::{RelayEnvelopePrefix, TunnelHeader, open_relay_payload, peek_hairpin_meta};

const KEY_1_TO_2: [u8; 32] = [0x11; 32];
const KEY_2_TO_1: [u8; 32] = [0x22; 32];
const RELAY_DST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 90);

fn relay_dir() -> Arc<InMemoryDirectory> {
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let job_id = JobId::new(7, 707);
    dir.set_dedicated_ip(IpAddr::V4(RELAY_DST), LookupResult::Found(job_id));
    dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: 200,
            worker_addr: "127.0.0.1:9".parse().unwrap(),
            epoch: PlacementEpoch(11),
            network_id: 555,
            region_id: 2,
        }),
    );
    dir
}

fn relay_peer(local: u16) -> RemoteRegionPeer {
    let (region_id, tx_key, rx_key) = if local == 1 {
        (2, KEY_1_TO_2, KEY_2_TO_1)
    } else {
        (1, KEY_2_TO_1, KEY_1_TO_2)
    };
    RemoteRegionPeer {
        region_id,
        peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
        key_id: 1,
        tx_key,
        rx_key,
    }
}

fn relay_router(local: u16) -> EdgeRouter {
    let dir = relay_dir();
    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: local,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    router.add_remote_region_peer(relay_peer(local));
    router
}

fn relay_frame(router: &mut EdgeRouter) -> Vec<u8> {
    let mut pkt = [0u8; 28];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
    pkt[9] = 17;
    pkt[12..16].copy_from_slice(&[203, 0, 113, 1]);
    pkt[16..20].copy_from_slice(&RELAY_DST.octets());
    let RouteAction::HairpinToRegion { frame, .. } =
        router.route_internet_packet(&pkt, Instant::now())
    else {
        panic!("expected HairpinToRegion");
    };
    frame
}

fn relay_sender(frame: &[u8]) -> [u8; 16] {
    peek_hairpin_meta(frame).unwrap().sender
}

fn relay_key_nonce(frame: &[u8]) -> ([u8; 32], [u8; 12]) {
    let prefix = peek_hairpin_meta(frame).unwrap().prefix();
    let key = derive_relay_subkey(&KEY_1_TO_2, 1, 2, prefix.key_id, &prefix.sender);
    (key.0, prefix.nonce())
}

fn set_relay_sender(router: &mut EdgeRouter, sender: [u8; 16], seq: u64) {
    let state = router.region_peers.get_mut(&2).unwrap();
    state.tx = RelaySender {
        subkey: derive_relay_subkey(&state.peer.tx_key, 1, 2, state.peer.key_id, &sender),
        sender,
        seq,
    };
}

fn relayed(rx: &mut EdgeRouter, frame: &[u8]) -> bool {
    matches!(
        rx.handle_inter_region_frame(frame, Instant::now()),
        InterRegionAction::ForwardToWorker { .. }
    )
}

#[test]
fn relay_restarted_sender_with_equal_low_bits_and_earlier_clock() {
    let mut rx = relay_router(2);
    let mut tx = relay_router(1);
    set_relay_sender(&mut tx, [7; 16], 100);
    let old: Vec<Vec<u8>> = (0..3).map(|_| relay_frame(&mut tx)).collect();
    for f in &old {
        assert!(relayed(&mut rx, f));
    }
    let mut restarted = relay_router(1);
    let mut sender = [7; 16];
    sender[6] ^= 1;
    set_relay_sender(&mut restarted, sender, 100);
    let new = relay_frame(&mut restarted);
    assert!(
        old.iter()
            .all(|f| relay_key_nonce(f) != relay_key_nonce(&new))
    );
    assert!(relayed(&mut rx, &new));
    assert!(relayed(&mut rx, &relay_frame(&mut restarted)));
    for f in &old {
        assert!(!relayed(&mut rx, f));
    }
}

#[test]
fn re_registered_peer_keeps_its_nonce_sequence() {
    let mut tx = relay_router(1);
    let first = relay_frame(&mut tx);
    tx.add_remote_region_peer(relay_peer(1));
    let second = relay_frame(&mut tx);
    let a = peek_hairpin_meta(&first).unwrap();
    let b = peek_hairpin_meta(&second).unwrap();
    assert_eq!(a.sender, b.sender);
    assert_eq!(a.seq + 1, b.seq);
    assert_ne!(a.prefix().nonce(), b.prefix().nonce());
}

#[test]
fn re_registered_peer_keeps_its_replay_window() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let first = relay_frame(&mut tx);
    assert!(relayed(&mut rx, &first));
    rx.add_remote_region_peer(relay_peer(2));
    assert!(!relayed(&mut rx, &first));
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
}

#[test]
fn key_rotation_unwedges_a_window_pushed_ahead_by_a_future_frame() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let year_ns = 365 * 24 * 3600 * 1_000_000_000u64;
    let state = tx.region_peers.get_mut(&2).unwrap();
    state.tx.seq += year_ns;
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    tx.region_peers.get_mut(&2).unwrap().tx.seq -= year_ns;
    assert!(!relayed(&mut rx, &relay_frame(&mut tx)));

    let rotate = |mut peer: RemoteRegionPeer| {
        peer.key_id = 2;
        peer.tx_key[0] ^= 0xFF;
        peer.rx_key[0] ^= 0xFF;
        peer
    };
    tx.add_remote_region_peer(rotate(relay_peer(1)));
    rx.add_remote_region_peer(rotate(relay_peer(2)));
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
}

#[test]
fn relay_receive_key_rotation_forgets_the_cached_subkey_and_window() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let sender = [7; 16];
    set_relay_sender(&mut tx, sender, 500);
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    let held_back = relay_frame(&mut tx);

    let new_key = [0x33; 32];
    rx.try_add_remote_region_peer(RemoteRegionPeer {
        rx_key: new_key,
        ..relay_peer(2)
    })
    .unwrap();
    assert_eq!(
        rx.handle_inter_region_frame(&held_back, Instant::now()),
        InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
    );

    tx.try_add_remote_region_peer(RemoteRegionPeer {
        tx_key: new_key,
        ..relay_peer(1)
    })
    .unwrap();
    set_relay_sender(&mut tx, sender, 1);
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
}

#[test]
fn relay_receive_key_rotation_clears_retired_senders_and_the_floor() {
    let mut rx = relay_router(2);
    retire_delivered_sender(&mut rx);
    rx.region_peers.get_mut(&1).unwrap().rx.floor = 77;
    let new_key = [0x33; 32];
    rx.try_add_remote_region_peer(RemoteRegionPeer {
        rx_key: new_key,
        ..relay_peer(2)
    })
    .unwrap();
    assert!(rx.region_peers[&1].rx == RxWindows::default());

    let mut tx = relay_router(1);
    tx.try_add_remote_region_peer(RemoteRegionPeer {
        tx_key: new_key,
        ..relay_peer(1)
    })
    .unwrap();
    set_relay_sender(&mut tx, [7; 16], 1);
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
}

#[test]
fn relay_concurrent_senders_with_matching_outer_bytes() {
    let send = |middle| {
        std::thread::spawn(move || {
            let mut router = relay_router(1);
            let mut sender = [5; 16];
            sender[8] = middle;
            set_relay_sender(&mut router, sender, 100);
            (0..200)
                .map(|_| relay_frame(&mut router))
                .collect::<Vec<_>>()
        })
    };
    let first = send(1);
    let second = send(2);
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    let mut rx = relay_router(2);
    for (a, b) in first.iter().zip(&second) {
        let a_meta = peek_hairpin_meta(a).unwrap();
        let b_meta = peek_hairpin_meta(b).unwrap();
        assert_eq!(a_meta.seq, b_meta.seq);
        let start = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
        let end = start + a_meta.header.payload_len as usize;
        assert_ne!(a[start..end], b[start..end]);
        for frame in [a, b] {
            assert!(relayed(&mut rx, frame));
            assert!(!relayed(&mut rx, frame));
        }
    }
    for frame in first.iter().chain(&second) {
        assert!(!relayed(&mut rx, frame));
    }
}

fn retire_delivered_sender(rx: &mut EdgeRouter) -> (Vec<u8>, Vec<u8>) {
    let mut refreshed = relay_router(1);
    assert!(relayed(rx, &relay_frame(&mut refreshed)));

    let mut tx = relay_router(1);
    set_relay_sender(&mut tx, [7; 16], 100);
    let delivered = relay_frame(&mut tx);
    let held_back = relay_frame(&mut tx);
    assert!(relayed(rx, &delivered));
    for _ in 2..MAX_RX_SENDERS_PER_REGION {
        assert!(relayed(rx, &relay_frame(&mut relay_router(1))));
    }
    assert!(relayed(rx, &relay_frame(&mut refreshed)));
    assert!(rx.region_peers[&1].rx.retired.is_empty());
    assert!(relayed(rx, &relay_frame(&mut relay_router(1))));

    let state = &rx.region_peers[&1].rx;
    let meta = peek_hairpin_meta(&delivered).unwrap();
    assert_eq!(state.live.len(), MAX_RX_SENDERS_PER_REGION);
    assert!(!state.live.contains_key(&meta.sender));
    assert_eq!(state.retired.len(), 1);
    assert_eq!(state.retired.get(&meta.sender), Some(&meta.seq));
    (delivered, held_back)
}

#[test]
fn evicted_senders_cannot_replay_delivered_frames() {
    let mut rx = relay_router(2);
    let (delivered, held_back) = retire_delivered_sender(&mut rx);
    assert!(!relayed(&mut rx, &delivered));
    assert!(relayed(&mut rx, &held_back));
    assert!(!relayed(&mut rx, &held_back));
    assert!(!relayed(&mut rx, &delivered));
}

#[test]
fn relay_bad_tag_from_a_retired_sender_keeps_its_bound() {
    let mut rx = relay_router(2);
    let (delivered, held_back) = retire_delivered_sender(&mut rx);
    let before = rx.region_peers[&1].rx.clone();
    let mut forged = held_back.clone();
    *forged.last_mut().unwrap() ^= 1;
    assert_eq!(
        rx.handle_inter_region_frame(&forged, Instant::now()),
        InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
    );
    assert!(rx.region_peers[&1].rx == before);
    assert!(!relayed(&mut rx, &delivered));
    assert!(relayed(&mut rx, &held_back));
}

#[test]
fn long_lived_edge_keeps_getting_through_after_sender_churn() {
    let mut rx = relay_router(2);
    let mut long_lived = relay_router(1);
    assert!(relayed(&mut rx, &relay_frame(&mut long_lived)));
    for _ in 0..2 * MAX_RX_SENDERS_PER_REGION {
        assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
    }
    for i in 0..1000 {
        assert!(relayed(&mut rx, &relay_frame(&mut long_lived)));
        if i % 10 == 0 {
            assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
        }
    }
}

#[test]
fn overflowing_retired_senders_still_cannot_replay_delivered_frames() {
    let mut rx = relay_router(2);
    let (delivered, held_back) = retire_delivered_sender(&mut rx);
    for _ in 0..MAX_RETIRED_SENDERS_PER_REGION {
        assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
    }
    let state = &rx.region_peers[&1].rx;
    let sender = relay_sender(&delivered);
    assert_eq!(state.retired.len(), MAX_RETIRED_SENDERS_PER_REGION);
    assert!(!state.live.contains_key(&sender));
    assert!(!state.retired.contains_key(&sender));
    assert!(!relayed(&mut rx, &delivered));
    assert!(relayed(&mut rx, &held_back));
    assert!(!relayed(&mut rx, &held_back));
    assert!(!relayed(&mut rx, &delivered));
    assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
}

#[test]
fn edges_sharing_a_region_never_repeat_a_subkey_and_nonce() {
    let mut a = relay_router(1);
    let mut b = relay_router(1);
    assert_ne!(a.region_peers[&2].tx.sender, b.region_peers[&2].tx.sender);
    let a: HashSet<_> = (0..100)
        .map(|_| relay_key_nonce(&relay_frame(&mut a)))
        .collect();
    let b: HashSet<_> = (0..100)
        .map(|_| relay_key_nonce(&relay_frame(&mut b)))
        .collect();
    assert_eq!(a.len(), 100);
    assert_eq!(b.len(), 100);
    assert!(a.is_disjoint(&b));
}

#[test]
fn relay_rejects_immediate_and_aged_duplicate_until_receiver_restart() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let first = relay_frame(&mut tx);
    assert!(relayed(&mut rx, &first));
    assert!(!relayed(&mut rx, &first));
    for _ in 0..200 {
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    }
    assert!(!relayed(&mut rx, &first));
    assert_eq!(rx.metrics.hairpin_replay_rejects, 2);
    let mut restarted = relay_router(2);
    assert!(relayed(&mut restarted, &first));
    assert!(!relayed(&mut restarted, &first));
}

#[test]
fn relay_tampering_is_counted_without_admitting_sender() {
    let mut rx = relay_router(2);
    let mut tx = relay_router(1);
    set_relay_sender(&mut tx, [7; 16], 100);
    let good = relay_frame(&mut tx);
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 1;
        assert!(!relayed(&mut rx, &bad), "offset {i}");
        assert_eq!(
            rx.metrics.hairpin_auth_failures,
            (i + 1) as u64,
            "offset {i}"
        );
        let state = &rx.region_peers[&1].rx;
        assert!(state.live.is_empty() && state.retired.is_empty());
        assert_eq!((state.floor, state.clock), (0, 0));
    }
    let mut downgraded = good.clone();
    assert_eq!(downgraded[4], 2);
    downgraded[4] = 1;
    assert_eq!(
        peek_hairpin_meta(&downgraded),
        Err(crate::tunnel::HairpinError::Wire(
            rvisor_protocol::WireError::UnsupportedVersion(1)
        ))
    );
    assert!(matches!(
        rx.handle_inter_region_frame(&downgraded, Instant::now()),
        InterRegionAction::Dropped(_)
    ));
    assert!(relayed(&mut rx, &good));
}

#[test]
fn relay_garbage_tag_flood_preserves_live_and_retired_state() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let first = relay_frame(&mut tx);
    assert!(relayed(&mut rx, &first));
    let retired_frame = relay_frame(&mut relay_router(1));
    assert!(relayed(&mut rx, &retired_frame));
    for _ in 0..MAX_RX_SENDERS_PER_REGION {
        assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
    }
    let live_frame = relay_frame(&mut tx);
    assert!(relayed(&mut rx, &live_frame));
    let before = &rx.region_peers[&1].rx;
    let retired = before.retired.clone();
    let floor = before.floor;
    let clock = before.clock;
    let mut bad = live_frame.clone();
    *bad.last_mut().unwrap() ^= 1;
    for _ in 0..512 {
        SystemRandom::new().fill(&mut bad[50..66]).unwrap();
        assert_eq!(
            rx.handle_inter_region_frame(&bad, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );
    }
    let after = &rx.region_peers[&1].rx;
    assert_eq!(after.live.len(), MAX_RX_SENDERS_PER_REGION);
    assert!(after.live.contains_key(&relay_sender(&live_frame)));
    assert_eq!((after.floor, after.clock), (floor, clock));
    assert_eq!(after.retired, retired);
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    assert!(!relayed(&mut rx, &first));
}

#[test]
fn relay_tampered_frame_from_a_known_sender_leaves_its_window() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    let held_back = relay_frame(&mut tx);
    let ahead = (0..300).map(|_| relay_frame(&mut tx)).last().unwrap();
    let mut bad = ahead.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(
        rx.handle_inter_region_frame(&bad, Instant::now()),
        InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
    );
    assert!(relayed(&mut rx, &held_back));
    assert!(relayed(&mut rx, &ahead));
}

#[test]
fn relay_sequence_seed_clamps_the_clock() {
    let max = RELAY_SEQ_LIMIT / 2;
    for (clock, expected) in [
        (0, 1),
        (1, 1),
        (12345, 12345),
        (max, max),
        (RELAY_SEQ_LIMIT, max),
        (u64::MAX, max),
    ] {
        assert_eq!(relay_sequence_seed(u128::from(clock)), expected);
    }
    assert_eq!(relay_sequence_seed(u128::MAX), max);
}

#[test]
fn relay_sequence_limit_rotates_identity_and_subkey() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    tx.region_peers.get_mut(&2).unwrap().tx.seq = RELAY_SEQ_LIMIT - 1;
    let old_key = tx.region_peers[&2].tx.subkey;
    let last = relay_frame(&mut tx);
    let rotated = relay_frame(&mut tx);
    let next = relay_frame(&mut tx);
    let a = peek_hairpin_meta(&last).unwrap();
    let b = peek_hairpin_meta(&rotated).unwrap();
    let c = peek_hairpin_meta(&next).unwrap();
    assert_eq!(a.seq, RELAY_SEQ_LIMIT - 1);
    assert!(b.seq < RELAY_SEQ_LIMIT);
    assert_ne!(a.sender, b.sender);
    assert!(tx.region_peers[&2].tx.subkey != old_key);
    assert_eq!(b.sender, c.sender);
    assert_eq!(b.seq + 1, c.seq);
    for f in [&last, &rotated, &next] {
        assert!(relayed(&mut rx, f));
        assert!(!relayed(&mut rx, f));
    }
}

#[test]
fn relay_changes_sender_only_on_transmit_key_or_id_update() {
    let mut tx = relay_router(1);
    let first = relay_frame(&mut tx);
    let mut peer = relay_peer(1);
    peer.rx_key[1] ^= 1;
    tx.try_add_remote_region_peer(peer.clone()).unwrap();
    let second = relay_frame(&mut tx);
    assert_eq!(relay_sender(&first), relay_sender(&second));
    assert_eq!(
        peek_hairpin_meta(&first).unwrap().seq + 1,
        peek_hairpin_meta(&second).unwrap().seq
    );
    peer.tx_key[1] ^= 1;
    tx.try_add_remote_region_peer(peer.clone()).unwrap();
    let third = relay_frame(&mut tx);
    assert_ne!(relay_sender(&second), relay_sender(&third));
    peer.key_id += 1;
    tx.try_add_remote_region_peer(peer).unwrap();
    assert_ne!(relay_sender(&third), relay_sender(&relay_frame(&mut tx)));
    assert!(matches!(
        tx.try_add_remote_region_peer(relay_peer(1)),
        Err(PeerRegistrationError::RetiredKeyReused { .. })
    ));
}

#[test]
fn relay_refuses_flat_regional_key_envelope() {
    let good = relay_frame(&mut relay_router(1));
    let meta = peek_hairpin_meta(&good).unwrap();
    let subkey = derive_relay_subkey(&KEY_1_TO_2, 1, 2, meta.key_id, &meta.sender);
    let mut plaintext = open_relay_payload(&good, &meta, &subkey).unwrap();
    let mut old = meta.header.encode().unwrap().to_vec();
    let nonce = [7; 12];
    old.extend_from_slice(&meta.key_id.to_le_bytes());
    old.extend_from_slice(&[0; 2]);
    old.extend_from_slice(&nonce);
    let tag = crate::crypto::aead_seal_in_place(&KEY_1_TO_2, &nonce, &old, &mut plaintext);
    old.extend(plaintext);
    old.extend(tag);
    let mut rx = relay_router(2);
    assert_eq!(
        rx.handle_inter_region_frame(&old, Instant::now()),
        InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
    );
}

#[test]
fn relay_refuses_regional_key_tag_for_unknown_and_live_senders() {
    let mut tx = relay_router(1);
    let mut rx = relay_router(2);
    let first = relay_frame(&mut tx);
    let next = relay_frame(&mut tx);
    let meta = peek_hairpin_meta(&next).unwrap();
    let mut payload = open_relay_payload(&next, &meta, &tx.region_peers[&2].tx.subkey).unwrap();
    let aad_len = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
    let mut forged = next[..aad_len].to_vec();
    let tag = crate::crypto::aead_seal_in_place(
        &KEY_1_TO_2,
        &meta.prefix().nonce(),
        &forged,
        &mut payload,
    );
    forged.extend(payload);
    forged.extend(tag);
    assert_eq!(peek_hairpin_meta(&forged).unwrap(), meta);

    for known in [false, true] {
        if known {
            assert!(relayed(&mut rx, &first));
        }
        let before = rx.region_peers[&1].rx.clone();
        assert_eq!(before.live.contains_key(&meta.sender), known);
        assert_eq!(
            rx.handle_inter_region_frame(&forged, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );
        assert!(rx.region_peers[&1].rx == before);
    }
    assert!(relayed(&mut rx, &next));
}
