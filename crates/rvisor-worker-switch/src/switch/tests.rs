use rvisor_protocol::{PlacementEpoch, ProjectId};

use crate::location::LocationAnswer;
use crate::policy::EgressPolicy;

use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::AtomicU32;

use crate::address::{build_ipv6_udp_packet, format_sandbox_internal_name};
use crate::dns::{DNS_TYPE_AAAA, InMemoryAliasDirectory, MockUpstreamResolver, build_dns_query};
use crate::nic::InMemoryNicPort;
use crate::tunnel::UdpTunnelTransport;

#[test]
fn own_tunnel_edge_matches_mapped_ipv4_and_preserves_ipv6_zones() {
    let mut cfg = SwitchConfig::new(1, 1, [0; 32], [0; 32]);
    for (local, edge, own) in [
        ("[::ffff:127.0.0.1]:42", "127.0.0.1:42", true),
        ("127.0.0.1:42", "[::ffff:127.0.0.1]:42", true),
        ("[::ffff:127.0.0.1]:42", "127.0.0.1:43", false),
        ("[fe80::1%1]:42", "[fe80::1%2]:42", false),
    ] {
        let edge = edge.parse().unwrap();
        cfg.authenticated_edges = HashSet::from([edge]);
        let result = cfg.validate_tunnel_addr(local.parse().unwrap());
        if own {
            assert!(matches!(result, Err(SwitchError::OwnTunnelEdge(e)) if e == edge));
        } else {
            result.unwrap();
        }
    }
}

struct CountingClock {
    now_ms: AtomicU64,
    reads: AtomicU64,
}

impl CountingClock {
    fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
            reads: AtomicU64::new(0),
        }
    }

    fn reset_reads(&self) {
        self.reads.store(0, Ordering::Release);
    }

    fn reads(&self) -> u64 {
        self.reads.load(Ordering::Acquire)
    }
}

impl MonotonicClock for CountingClock {
    fn now_ms(&self) -> u64 {
        self.reads.fetch_add(1, Ordering::AcqRel);
        self.now_ms.load(Ordering::Acquire)
    }
}

/// LocationLookup that returns `Pending` on the first lookup of `panic_id` and panics on the
/// second lookup (at release time), while returning `Pending` for all other IDs.
struct PanicOnSecondLookup {
    panic_id: JobId,
    calls: AtomicU32,
}

impl PanicOnSecondLookup {
    fn new(panic_id: JobId) -> Self {
        Self {
            panic_id,
            calls: AtomicU32::new(0),
        }
    }
}

impl LocationLookup for PanicOnSecondLookup {
    fn lookup(&self, _job_id: JobId) -> Option<LocationEntry> {
        None
    }

    fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
        if job_id == self.panic_id {
            let n = self.calls.fetch_add(1, Ordering::AcqRel);
            if n == 1 {
                panic!("simulated lookup panic on release of {job_id:?}");
            }
        }
        LocationAnswer::Pending
    }
}

fn test_switch(
    mut cfg: SwitchConfig,
    locations: Arc<dyn LocationLookup>,
    clock: Arc<dyn MonotonicClock>,
) -> Switch {
    cfg.tunnel_crypto.intra_region_key = Some([0x22; 32]);
    let transport =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind test tunnel");
    Switch::new(
        cfg,
        Arc::new(transport),
        locations,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
    )
    .expect("Switch::new")
}

fn assert_hold_accounting(sw: &Switch) {
    let st = sw.stats();
    let held_now = sw.held_location_frame_count() as u64;
    assert_eq!(
        st.location_held_frames,
        held_now
            + st.location_hold_released
            + st.location_hold_expired_drops
            + st.location_hold_unregister_drops
            + st.location_miss_drops
            + st.cross_tenant_drops
            + st.lease_fenced_drops
            + st.rate_limited_drops,
    );
}

#[test]
fn idle_hold_path_reads_clock_zero_times() {
    let clock = Arc::new(CountingClock::new(1_000));
    let sw = test_switch(
        SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]),
        Arc::new(crate::location::InMemoryLocationDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    // Drain any initial state and reset the clock counter.
    assert_eq!(sw.process_location_holds(), 0);
    clock.reset_reads();

    // With nothing held and no settle recorded, process_location_holds and next_hold_wait
    // perform zero clock reads over 1,000 idle calls.
    for _ in 0..1_000 {
        assert_eq!(sw.process_location_holds(), 0);
        assert_eq!(sw.next_hold_wait(), None);
    }
    assert_eq!(clock.reads(), 0);

    // Even after an unheld settle arrives, draining it with nothing held reads the clock 0
    // times.
    sw.on_location_settled(JobId::new(1, 999));
    assert_eq!(sw.settled_location_count(), 1);
    assert_eq!(sw.process_location_holds(), 0);
    assert_eq!(sw.settled_location_count(), 0);
    assert_eq!(clock.reads(), 0);

    // Over 1,000 idle poll_once calls, poll_sandbox_tx and poll_tunnel_rx each read the clock
    // once (2,000 total); process_location_holds adds 0 reads.
    for _ in 0..1_000 {
        assert_eq!(sw.poll_once(), 0);
    }
    assert_eq!(clock.reads(), 2_000);
}

#[test]
fn panic_during_release_lookup_cleans_up_checked_out_item() {
    for is_udp_dns in [false, true] {
        let clock = Arc::new(ManualClock::new(1_000));
        let dst_panic = JobId::new(1, 501);
        let dst_later = JobId::new(1, 502);
        let locations = Arc::new(PanicOnSecondLookup::new(dst_panic));

        let mut cfg = SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]);
        cfg.location_hold_ms = 500;
        cfg.location_hold_frames_per_sandbox = 2;
        let sw = test_switch(
            cfg,
            locations,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );

        let src_id = JobId::new(1, 500);
        let (port, warden) = InMemoryNicPort::pair(32);
        let ip_src = sw
            .register_sandbox(SandboxRegistration {
                job_id: src_id,
                tenant_id: 1,
                network_id: 42,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: crate::ratelimit::RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register src");

        // Item 1 (will panic at release) arrives at t = 1_000 -> deadline = 1_500.
        let ip_panic = sw.address_config().sandbox_ipv6(dst_panic);
        let ip_later = sw.address_config().sandbox_ipv6(dst_later);
        if is_udp_dns {
            let q = build_dns_query(1, &format_sandbox_internal_name(dst_panic), DNS_TYPE_AAAA);
            let pkt = build_ipv6_udp_packet(ip_src, sw.address_config().dns_ipv6, 40_001, 53, &q);
            warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
        } else {
            let pkt = build_ipv6_udp_packet(ip_src, ip_panic, 40_001, 50_001, b"panic-item");
            warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
        }
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 1);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

        // Item 2 arrives at t = 1_200 -> deadline = 1_700.
        clock.set_ms(1_200);
        let pkt2 = build_ipv6_udp_packet(ip_src, ip_later, 40_002, 50_002, b"later-item");
        warden.tx_send(NicFrame::new_ip(pkt2)).unwrap();
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 2);

        // Settle dst_panic and catch the panic thrown inside poll_once's release lookup.
        sw.on_location_settled(dst_panic);
        let res = catch_unwind(AssertUnwindSafe(|| sw.poll_once()));
        assert!(
            res.is_err(),
            "expected release lookup panic (dns={is_udp_dns})"
        );

        // CheckedOutHoldGuard must have unlinked and finished item 1, counted it, freed its
        // slot/budget, and re-synced earliest_hold_deadline_ms to item 2 (1_700).
        assert_eq!(sw.held_location_frame_count(), 1);
        assert_eq!(sw.stats().location_hold_unregister_drops, 1);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

        // At item 1's old deadline (1_500), next_hold_wait is 200 ms (NOT zero!), and item 2
        // stays held.
        clock.set_ms(1_500);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(200)));
        assert_eq!(sw.poll_once(), 0);
        assert_eq!(sw.held_location_frame_count(), 1);

        // At item 2's deadline (1_700), item 2 expires cleanly and next_hold_wait becomes None.
        clock.set_ms(1_700);
        assert_eq!(sw.next_hold_wait(), Some(Duration::ZERO));
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 0);
        assert_eq!(sw.next_hold_wait(), None);
        assert_eq!(sw.stats().location_hold_expired_drops, 1);
        assert_hold_accounting(&sw);
    }
}

#[test]
fn on_alias_settled_normalizes_and_ignores_invalid_aliases() {
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = test_switch(
        SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]),
        Arc::new(crate::location::InMemoryLocationDirectory::new()),
        clock,
    );

    let overlong = "a".repeat(64);
    for bad in ["", ".", "db..", "a.b", " db", "db ", "db\n", &overlong] {
        sw.on_alias_settled(42, bad);
    }
    assert_eq!(sw.settled_location_count(), 0);

    sw.on_alias_settled(42, "DB.");
    sw.on_alias_settled(42, "db");
    assert_eq!(sw.settled_location_count(), 1);
    assert_eq!(sw.process_location_holds(), 0);
    assert_eq!(sw.settled_location_count(), 0);
}

#[test]
fn panic_during_alias_release_lookup_cleans_up_checked_out_item() {
    struct PanicOnSecondAliasLookup {
        calls: AtomicU64,
    }
    impl AliasDirectory for PanicOnSecondAliasLookup {
        fn resolve_alias(
            &self,
            _tenant_id: ProjectId,
            _environment_id: u32,
            _network_id: u64,
            _alias: &str,
        ) -> Option<JobId> {
            None
        }
        fn resolve_alias_or_pending(
            &self,
            _tenant_id: ProjectId,
            _environment_id: u32,
            _network_id: u64,
            _alias: &str,
            _requester: JobId,
        ) -> crate::api_alias::AliasAnswer {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                crate::api_alias::AliasAnswer::Pending
            } else {
                panic!("simulated alias release lookup panic");
            }
        }
    }

    let clock = Arc::new(ManualClock::new(1_000));
    let dst_later = JobId::new(1, 502);
    let locations = Arc::new(PanicOnSecondLookup::new(JobId::new(1, 999)));
    let aliases = Arc::new(PanicOnSecondAliasLookup {
        calls: AtomicU64::new(0),
    });

    let mut cfg = SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]);
    cfg.location_hold_ms = 500;
    cfg.location_hold_frames_per_sandbox = 2;
    let sw = Switch::new(
        cfg,
        Arc::new(
            crate::tunnel::UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind"),
        ),
        locations,
        aliases,
        Arc::new(crate::dns::MockUpstreamResolver::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        None,
    )
    .expect("Switch::new");

    let src_id = JobId::new(1, 500);
    let (port, warden) = InMemoryNicPort::pair(32);
    let ip_src = sw
        .register_sandbox(SandboxRegistration {
            job_id: src_id,
            tenant_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: crate::ratelimit::RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register src");

    // Item 1 (cold alias, panics on release) arrives at t = 1_000 -> deadline = 1_500.
    let q = build_dns_query(1, "boom.rvisor.internal", DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(ip_src, sw.address_config().dns_ipv6, 40_001, 53, &q);
    warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

    // Item 2 arrives at t = 1_200 -> deadline = 1_700.
    clock.set_ms(1_200);
    let ip_later = sw.address_config().sandbox_ipv6(dst_later);
    let pkt2 = build_ipv6_udp_packet(ip_src, ip_later, 40_002, 50_002, b"later-item");
    warden.tx_send(NicFrame::new_ip(pkt2)).unwrap();
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 2);

    // Settle alias and catch the panic thrown inside poll_once's release lookup.
    sw.on_alias_settled(42, "BOOM.");
    let res = catch_unwind(AssertUnwindSafe(|| sw.poll_once()));
    assert!(res.is_err(), "expected alias release lookup panic");

    // CheckedOutHoldGuard must have unlinked and finished item 1, counted it, and re-synced
    // earliest_hold_deadline_ms to item 2 (1_700).
    assert_eq!(sw.held_location_frame_count(), 1);
    assert_eq!(sw.stats().location_hold_unregister_drops, 1);
    assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

    clock.set_ms(1_500);
    assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(200)));
    assert_eq!(sw.poll_once(), 0);
    assert_eq!(sw.held_location_frame_count(), 1);

    clock.set_ms(1_700);
    assert_eq!(sw.next_hold_wait(), Some(Duration::ZERO));
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(sw.next_hold_wait(), None);
    assert_eq!(sw.stats().location_hold_expired_drops, 1);
    assert_hold_accounting(&sw);
}

#[test]
fn switch_tunnel_rx_rejects_replays_accepts_out_of_order_and_ignores_forged_high_seq() {
    use crate::address::build_ipv6_udp_packet;
    use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
    use crate::location::InMemoryLocationDirectory;
    use crate::nic::InMemoryNicPort;
    use crate::policy::EgressPolicy;
    use crate::tunnel::{
        TunnelCrypto, TunnelFlags, TunnelHeader, UdpTunnelTransport, encode_tunnel_datagram,
    };
    use rvisor_protocol::PlacementEpoch;

    let key = [0x42u8; 32];
    let cfg = SwitchConfig::new(1, 1, key, [0x11u8; 32]);
    let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
    let sw_addr = transport.local_addr();
    let sw = Switch::new(
        cfg,
        transport,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(ManualClock::new(1_000)),
        None,
    )
    .expect("Switch::new");

    let dst_id = JobId::new(1, 700);
    let src_id = JobId::new(1, 701);
    let (port, warden) = InMemoryNicPort::pair(32);
    let dst_ip = sw
        .register_sandbox(SandboxRegistration {
            job_id: dst_id,
            tenant_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: crate::ratelimit::RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register dst");
    let src_ip = sw.address_config().sandbox_ipv6(src_id);

    let sender_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let crypto = TunnelCrypto {
        inter_region_key: key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let make_frame = |body: &[u8]| {
        let pkt = build_ipv6_udp_packet(src_ip, dst_ip, 5000, 6000, body);
        let hdr = TunnelHeader::data(
            dst_id,
            42,
            PlacementEpoch(1),
            2, // remote region -> inter-region AEAD encrypted
            1, // local region
            TunnelFlags::NONE,
            pkt.len() as u32,
        );
        encode_tunnel_datagram(hdr, &pkt, &crypto, &nonce_gen).unwrap()
    };

    // Generate 3 ordered encrypted frames: f1 (seq S), f2 (seq S+1), f3 (seq S+2).
    let f1 = make_frame(b"pkt-1");
    let f2 = make_frame(b"pkt-2");
    let f3 = make_frame(b"pkt-3");

    // 1. Send forged/tampered f3 with high seq + 1000: must fail AEAD and NOT advance replay state!
    let mut forged = f3.clone();
    // Bump seq in AeadEnvelopePrefix (bytes 56..64) by 1000 so tag is invalid.
    let seq = u64::from_le_bytes(forged[56..64].try_into().unwrap());
    forged[56..64].copy_from_slice(&(seq + 1000).to_le_bytes());
    sender_sock.send_to(&forged, sw_addr).unwrap();
    let mut rx = Vec::new();
    for _ in 0..20 {
        sw.poll_tunnel_rx();
        if sw.stats().crypto_auth_drops >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(sw.stats().crypto_auth_drops, 1);
    assert_eq!(warden.rx_recv_batch(&mut rx, 16), 0);

    // 2. Send f3 first, then out-of-order f1 and f2: all 3 must be accepted!
    sender_sock.send_to(&f3, sw_addr).unwrap();
    sender_sock.send_to(&f1, sw_addr).unwrap();
    sender_sock.send_to(&f2, sw_addr).unwrap();
    for _ in 0..50 {
        sw.poll_tunnel_rx();
        warden.rx_recv_batch(&mut rx, 16);
        if rx.len() == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        rx.len(),
        3,
        "all 3 out-of-order frames within window must be delivered"
    );
    assert_eq!(sw.stats().tunnel_rx_datagrams, 3);

    // 3. Replay f1 and f3: both must be dropped by the sliding replay window!
    rx.clear();
    let drops_before = sw.stats().crypto_auth_drops;
    sender_sock.send_to(&f1, sw_addr).unwrap();
    sender_sock.send_to(&f3, sw_addr).unwrap();
    for _ in 0..50 {
        sw.poll_tunnel_rx();
        if sw.stats().crypto_auth_drops >= drops_before + 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(sw.stats().crypto_auth_drops, drops_before + 2);
    assert_eq!(
        warden.rx_recv_batch(&mut rx, 16),
        0,
        "replayed frames must not be delivered"
    );
}
