#![forbid(unsafe_code)]

//! Integration tests for private mesh memberships in `rvisor-worker-switch`.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    DNS_TYPE_AAAA, DnsMessage, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    InMemoryNicPort, LocationEntry, MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, ManualClock, MeshSet,
    MeshSetError, MockUpstreamResolver, NicFrame, NonceGenerator, RCODE_NOERROR, RCODE_NXDOMAIN,
    RateLimits, SandboxRegistration, Switch, SwitchConfig, SwitchError, TransportMeta,
    TunnelCrypto, TunnelFlags, TunnelHeader, UdpTunnelTransport, WardenNicHandle, build_dns_query,
    build_ipv6_udp_packet, encode_dns_name, encode_tunnel_datagram, format_sandbox_internal_name,
    parse_ip_packet,
};

const WAIT: Duration = Duration::from_secs(10);

struct MeshCluster {
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    inter_region_key: [u8; 32],
    policy_token_key: [u8; 32],
}

impl MeshCluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
            aliases: Arc::new(InMemoryAliasDirectory::new()),
            upstream: Arc::new(MockUpstreamResolver::new()),
            clock: Arc::new(ManualClock::new(1_000)),
            inter_region_key: [0x3Cu8; 32],
            policy_token_key: [0xA5u8; 32],
        }
    }

    fn spawn_switch(&self, worker_id: u64, region_id: u16) -> Switch {
        let cfg = SwitchConfig::new(
            worker_id,
            region_id,
            self.inter_region_key,
            self.policy_token_key,
        );
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        Switch::new(
            cfg,
            transport,
            Arc::clone(&self.locations) as Arc<dyn rvisor_worker_switch::LocationLookup>,
            Arc::clone(&self.aliases) as Arc<dyn rvisor_worker_switch::AliasDirectory>,
            Arc::clone(&self.upstream) as Arc<dyn rvisor_worker_switch::UpstreamResolver>,
            Arc::clone(&self.clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
            None,
        )
        .expect("create switch")
    }

    fn register(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        mesh_ids: MeshSet,
    ) -> (Ipv6Addr, WardenNicHandle) {
        self.register_in_env(sw, job_id, tenant_id, 0, network_id, mesh_ids)
    }

    fn register_in_env(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
    ) -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(256);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register sandbox");
        if environment_id != 0 || !mesh_ids.is_empty() {
            sw.set_mesh_memberships(job_id, environment_id, mesh_ids)
                .expect("set_mesh_memberships");
        }
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
        });
        (ipv6, warden)
    }
}

fn poll_until(what: &str, switches: &[&Switch], mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if work == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn send_udp_v6(warden: &WardenNicHandle, src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) {
    let pkt = build_ipv6_udp_packet(src, dst, 4000, 5000, payload);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send");
}

fn recv_one(warden: &WardenNicHandle) -> Option<NicFrame> {
    let mut out = Vec::new();
    warden.rx_recv_batch(&mut out, 1);
    out.into_iter().next()
}

fn query_dns_aaaa_wire(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> (Vec<u8>, DnsMessage) {
    let dns_ip = sw.address_config().dns_ipv6;
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, 53000 + txid, 53, &query);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send");

    let mut reply = None;
    poll_until("DNS reply", &[sw], || {
        reply = recv_one(warden);
        reply.is_some()
    });
    let frame = reply.unwrap();
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 DNS reply");
    assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    let wire = frame.payload[payload_offset..payload_offset + payload_len].to_vec();
    let msg = DnsMessage::parse(&wire).expect("valid DNS wire reply");
    (wire, msg)
}

fn query_dns_aaaa(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> DnsMessage {
    query_dns_aaaa_wire(sw, warden, src_ip, txid, name).1
}

fn parse_single_aaaa_answer(msg: &DnsMessage) -> Ipv6Addr {
    assert_eq!(msg.rcode(), RCODE_NOERROR);
    assert_eq!(msg.answers.len(), 1);
    let octets: [u8; 16] = msg.answers[0]
        .rdata
        .as_slice()
        .try_into()
        .expect("AAAA rdata must be 16 bytes");
    Ipv6Addr::from(octets)
}

fn assert_same_negative_dns_reply(
    actual_name: &str,
    actual_wire: &[u8],
    actual_msg: &DnsMessage,
    unknown_name: &str,
    unknown_wire: &[u8],
    unknown_msg: &DnsMessage,
) {
    assert_eq!(unknown_msg.rcode(), RCODE_NXDOMAIN);
    assert!(unknown_msg.answers.is_empty());
    assert!(unknown_msg.authorities.is_empty());
    assert!(unknown_msg.additional.is_empty());

    assert_eq!(actual_msg.rcode(), unknown_msg.rcode());
    assert_eq!(actual_msg.flags, unknown_msg.flags);
    assert_eq!(actual_msg.answers, unknown_msg.answers);
    assert_eq!(actual_msg.authorities, unknown_msg.authorities);
    assert_eq!(actual_msg.additional, unknown_msg.additional);

    // Compare the raw DNS wire bytes apart from the 2-byte query id and the echoed question name
    // (which carries the queried domain). Every header byte after the id, plus qtype/qclass and
    // all trailing section bytes, must be byte-for-byte identical.
    let mut encoded_actual = Vec::new();
    encode_dns_name(&mut encoded_actual, actual_name);
    let mut encoded_unknown = Vec::new();
    encode_dns_name(&mut encoded_unknown, unknown_name);

    assert_eq!(&actual_wire[2..12], &unknown_wire[2..12]);
    assert_eq!(
        &actual_wire[12..12 + encoded_actual.len()],
        encoded_actual.as_slice()
    );
    assert_eq!(
        &unknown_wire[12..12 + encoded_unknown.len()],
        encoded_unknown.as_slice()
    );
    assert_eq!(
        &actual_wire[12 + encoded_actual.len()..],
        &unknown_wire[12 + encoded_unknown.len()..]
    );
}

#[test]
fn same_switch_shared_mesh_forwards_and_counts() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    let (ip_a, warden_a) = cluster.register(&sw, job_a, 1, 10, MeshSet::EMPTY);
    let (ip_b, warden_b) = cluster.register(&sw, job_b, 1, 20, MeshSet::EMPTY);

    assert_eq!(sw.mesh_memberships(job_a), Some(MeshSet::EMPTY));
    assert_eq!(sw.mesh_memberships(JobId::new(9, 9)), None);
    assert!(matches!(
        sw.set_mesh_memberships(JobId::new(9, 9), 0, MeshSet::EMPTY),
        Err(SwitchError::SandboxNotFound(_))
    ));

    // Different home networks and no shared mesh -> dropped and counted in cross_tenant_drops.
    send_udp_v6(&warden_a, ip_a, ip_b, b"blocked");
    sw.poll_once();
    assert!(recv_one(&warden_b).is_none());
    let st = sw.stats();
    assert_eq!(st.cross_tenant_drops, 1);
    assert_eq!(st.local_forwarded_frames, 0);
    assert_eq!(st.mesh_forwarded_frames, 0);

    // Join both sandboxes to the same mesh -> frames flow and counters rise.
    let mesh = MeshSet::new(&[MESH_ID_BIT | 1]).unwrap();
    sw.set_mesh_memberships(job_a, 0, mesh).unwrap();
    sw.set_mesh_memberships(job_b, 0, mesh).unwrap();
    assert_eq!(sw.mesh_memberships(job_a), Some(mesh));

    send_udp_v6(&warden_a, ip_a, ip_b, b"hello-mesh");
    sw.poll_once();
    let got_b = recv_one(&warden_b).expect("B must receive frame via shared mesh");
    assert!(got_b.payload.ends_with(b"hello-mesh"));

    send_udp_v6(&warden_b, ip_b, ip_a, b"reply-mesh");
    sw.poll_once();
    let got_a = recv_one(&warden_a).expect("A must receive reply via shared mesh");
    assert!(got_a.payload.ends_with(b"reply-mesh"));

    let st = sw.stats();
    assert_eq!(st.local_forwarded_frames, 2);
    assert_eq!(st.mesh_forwarded_frames, 2);
    assert_eq!(st.cross_tenant_drops, 1);
}

#[test]
fn multi_mesh_hub_reaches_both_spokes_but_spokes_are_isolated() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 10;
    let mesh_b = MESH_ID_BIT | 20;

    let (ip_hub, warden_hub) = cluster.register(
        &sw,
        JobId::new(1, 1),
        1,
        10,
        MeshSet::new(&[mesh_a, mesh_b]).unwrap(),
    );
    let (ip_a, warden_a) = cluster.register(
        &sw,
        JobId::new(1, 2),
        1,
        20,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    let (ip_b, warden_b) = cluster.register(
        &sw,
        JobId::new(1, 3),
        1,
        30,
        MeshSet::new(&[mesh_b]).unwrap(),
    );

    // Hub reaches peer A and peer B, and both reach Hub.
    send_udp_v6(&warden_hub, ip_hub, ip_a, b"hub->a");
    send_udp_v6(&warden_hub, ip_hub, ip_b, b"hub->b");
    send_udp_v6(&warden_a, ip_a, ip_hub, b"a->hub");
    send_udp_v6(&warden_b, ip_b, ip_hub, b"b->hub");
    sw.poll_once();

    assert!(recv_one(&warden_a).unwrap().payload.ends_with(b"hub->a"));
    assert!(recv_one(&warden_b).unwrap().payload.ends_with(b"hub->b"));
    assert!(recv_one(&warden_hub).is_some());
    assert!(recv_one(&warden_hub).is_some());
    assert_eq!(sw.stats().mesh_forwarded_frames, 4);
    assert_eq!(sw.stats().cross_tenant_drops, 0);

    // Peer A and Peer B do not share a mesh and must not reach each other.
    send_udp_v6(&warden_a, ip_a, ip_b, b"a->b-nope");
    send_udp_v6(&warden_b, ip_b, ip_a, b"b->a-nope");
    sw.poll_once();

    assert!(recv_one(&warden_a).is_none());
    assert!(recv_one(&warden_b).is_none());
    assert_eq!(sw.stats().cross_tenant_drops, 2);
}

#[test]
fn two_switch_tunnel_shared_mesh_and_destination_revalidation() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 42]).unwrap();
    let job_a = JobId::new(1, 10);
    let job_b = JobId::new(1, 20);
    let (ip_a, warden_a) = cluster.register(&sw1, job_a, 1, 100, mesh);
    let (ip_b, warden_b) = cluster.register(&sw2, job_b, 1, 200, mesh);

    // Cross-switch delivery over the shared mesh.
    send_udp_v6(&warden_a, ip_a, ip_b, b"tunnel-mesh-ok");
    let mut got = None;
    poll_until("cross-switch mesh delivery", &[&sw1, &sw2], || {
        got = recv_one(&warden_b);
        got.is_some()
    });
    assert!(got.unwrap().payload.ends_with(b"tunnel-mesh-ok"));
    assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
    assert_eq!(sw2.stats().cross_tenant_drops, 0);

    // Remove destination's mesh membership on sw2 ONLY; sw1's location cache still believes
    // the mesh is shared and sends the frame into the tunnel, so sw2 MUST re-validate and drop.
    sw2.set_mesh_memberships(job_b, 0, MeshSet::EMPTY).unwrap();
    send_udp_v6(&warden_a, ip_a, ip_b, b"tunnel-mesh-revoked");
    poll_until("destination cross-tenant drop", &[&sw1, &sw2], || {
        sw2.stats().cross_tenant_drops == 1
    });
    assert_eq!(sw1.stats().mesh_forwarded_frames, 2);
    assert!(recv_one(&warden_b).is_none());
}

#[test]
fn removing_membership_stops_delivery_in_both_directions() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 7]).unwrap();
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    let (ip_a, warden_a) = cluster.register(&sw, job_a, 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register(&sw, job_b, 1, 20, mesh);

    // Works in both directions initially.
    send_udp_v6(&warden_a, ip_a, ip_b, b"before-ab");
    send_udp_v6(&warden_b, ip_b, ip_a, b"before-ba");
    sw.poll_once();
    assert!(recv_one(&warden_b).unwrap().payload.ends_with(b"before-ab"));
    assert!(recv_one(&warden_a).unwrap().payload.ends_with(b"before-ba"));

    // Remove A's membership; neither direction may deliver now.
    sw.set_mesh_memberships(job_a, 0, MeshSet::EMPTY).unwrap();
    send_udp_v6(&warden_a, ip_a, ip_b, b"after-ab");
    send_udp_v6(&warden_b, ip_b, ip_a, b"after-ba");
    sw.poll_once();

    assert!(recv_one(&warden_b).is_none());
    assert!(recv_one(&warden_a).is_none());
    assert_eq!(sw.stats().cross_tenant_drops, 2);
}

#[test]
fn mesh_dns_job_id_and_alias_resolution() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_1 = MESH_ID_BIT | 100;
    let mesh_2 = MESH_ID_BIT | 200;
    let job_a = JobId::new(2, 11);
    let job_b = JobId::new(2, 22);
    let job_c = JobId::new(2, 33);

    let (ip_a, warden_a) =
        cluster.register(&sw, job_a, 1, 10, MeshSet::new(&[mesh_1, mesh_2]).unwrap());
    let (ip_b, _warden_b) = cluster.register(&sw, job_b, 1, 20, MeshSet::new(&[mesh_1]).unwrap());
    let (ip_c, warden_c) = cluster.register(&sw, job_c, 1, 30, MeshSet::EMPTY);

    cluster.aliases.set_alias(1, 0, mesh_1, "db", job_b);
    cluster.aliases.set_alias(1, 0, 10, "home-wins", job_a);
    cluster.aliases.set_alias(1, 0, mesh_1, "home-wins", job_b);
    cluster.aliases.set_alias(1, 0, mesh_1, "order-test", job_b);
    cluster.aliases.set_alias(1, 0, mesh_2, "order-test", job_c);

    let job_b_name = format_sandbox_internal_name(job_b);

    // Member A resolves B by job-id label and by mesh alias.
    let resp_id = query_dns_aaaa(&sw, &warden_a, ip_a, 1, &job_b_name);
    assert_eq!(resp_id.rcode(), RCODE_NOERROR);
    assert_eq!(resp_id.answers.len(), 1);
    assert_eq!(resp_id.answers[0].rdata, ip_b.octets());

    let resp_alias = query_dns_aaaa(&sw, &warden_a, ip_a, 2, "db.rvisor.internal");
    assert_eq!(resp_alias.rcode(), RCODE_NOERROR);
    assert_eq!(resp_alias.answers.len(), 1);
    assert_eq!(resp_alias.answers[0].rdata, ip_b.octets());

    // Home alias takes precedence over mesh alias, and earlier mesh wins over later mesh.
    let resp_home = query_dns_aaaa(&sw, &warden_a, ip_a, 3, "home-wins.rvisor.internal");
    assert_eq!(resp_home.rcode(), RCODE_NOERROR);
    assert_eq!(resp_home.answers[0].rdata, ip_a.octets());

    let resp_order = query_dns_aaaa(&sw, &warden_a, ip_a, 4, "order-test.rvisor.internal");
    assert_eq!(resp_order.rcode(), RCODE_NOERROR);
    assert_eq!(resp_order.answers[0].rdata, ip_b.octets());

    // Non-member C receives the exact same negative answer (NXDOMAIN, no answers) as for an
    // unknown name, for both job-id label and mesh alias.
    let resp_unknown = query_dns_aaaa(&sw, &warden_c, ip_c, 5, "unknown.rvisor.internal");
    assert_eq!(resp_unknown.rcode(), RCODE_NXDOMAIN);
    assert!(resp_unknown.answers.is_empty());

    let resp_c_id = query_dns_aaaa(&sw, &warden_c, ip_c, 6, &job_b_name);
    assert_eq!(resp_c_id.rcode(), resp_unknown.rcode());
    assert_eq!(resp_c_id.answers.len(), resp_unknown.answers.len());

    let resp_c_alias = query_dns_aaaa(&sw, &warden_c, ip_c, 7, "db.rvisor.internal");
    assert_eq!(resp_c_alias.rcode(), resp_unknown.rcode());
    assert_eq!(resp_c_alias.answers.len(), resp_unknown.answers.len());
}

#[test]
fn disjoint_id_space_and_mesh_set_validation() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let (port, _warden) = InMemoryNicPort::pair(64);
    let err = sw
        .register_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 1),
            tenant_id: 1,
            network_id: MESH_ID_BIT | 1,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect_err("register_sandbox must reject network_id with MESH_ID_BIT set");
    assert!(matches!(err, SwitchError::InvalidConfig(_)));

    let err_prep = sw
        .prepare_move_in(
            JobId::new(1, 2),
            PlacementEpoch(2),
            MESH_ID_BIT | 2,
            0,
            MeshSet::EMPTY,
            None,
        )
        .expect_err("prepare_move_in must reject network_id with MESH_ID_BIT set");
    assert!(matches!(err_prep, SwitchError::InvalidConfig(_)));

    let (port2, _warden2) = InMemoryNicPort::pair(64);
    let err_attach = sw
        .attach_moved_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 2),
            tenant_id: 1,
            network_id: MESH_ID_BIT | 2,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port2),
            imported_state: None,
        })
        .expect_err("attach_moved_sandbox must reject network_id with MESH_ID_BIT set");
    assert!(matches!(err_attach, SwitchError::InvalidConfig(_)));

    // MeshSet::new accepts 4 ids and rejects 5 ids, duplicates, and ids without MESH_ID_BIT.
    assert_eq!(MAX_MESH_MEMBERSHIPS, 4);
    let four: Vec<u64> = (0..MAX_MESH_MEMBERSHIPS as u64)
        .map(|i| MESH_ID_BIT | i)
        .collect();
    assert_eq!(MeshSet::new(&four).unwrap().len(), 4);

    let five: Vec<u64> = (0..=MAX_MESH_MEMBERSHIPS as u64)
        .map(|i| MESH_ID_BIT | i)
        .collect();
    assert_eq!(
        MeshSet::new(&five),
        Err(MeshSetError::TooMany {
            count: 5,
            max: MAX_MESH_MEMBERSHIPS,
        })
    );

    let m = MESH_ID_BIT | 5;
    assert_eq!(MeshSet::new(&[m, m]), Err(MeshSetError::Duplicate(m)));
    assert_eq!(MeshSet::new(&[123]), Err(MeshSetError::MissingMeshBit(123)));
}

#[test]
fn move_cutover_carries_mesh_memberships_across_stragglers_and_move_in() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 55]).unwrap();
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    let (ip_a, warden_a) = cluster.register(&sw1, job_a, 1, 10, mesh);
    let (ip_b, _warden_b1) = cluster.register(&sw1, job_b, 1, 20, mesh);

    // Prepare move-in for B on sw2 with its mesh set, then move B out of sw1.
    sw2.prepare_move_in(
        job_b,
        PlacementEpoch(2),
        20,
        0,
        mesh,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in");
    let move_out = sw1
        .begin_move_out(job_b, 0, 2, sw2.local_tunnel_addr(), 1, PlacementEpoch(2))
        .expect("begin_move_out");

    // Local peer A on sw1 sends a frame while B is moving out (exercising the moving-out
    // source branch and sw2's pending_move_in mesh check).
    send_udp_v6(&warden_a, ip_a, ip_b, b"straggler-mesh");
    poll_until("move-in mesh frame buffered", &[&sw1, &sw2], || {
        sw2.stats().move_in_buffered_frames == 1
    });
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 1);

    let (port_b2, warden_b2) = InMemoryNicPort::pair(256);
    let summary = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 1,
            network_id: 20,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port_b2),
            imported_state: Some(rvisor_worker_switch::ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox");
    assert_eq!(summary.delivered_buffered_frames, 1);
    assert_eq!(sw2.mesh_memberships(job_b), Some(mesh));

    let got = recv_one(&warden_b2).expect("buffered mesh frame delivered on attach");
    assert!(got.payload.ends_with(b"straggler-mesh"));
}

#[test]
fn three_switch_remote_straggler_preserves_mesh_id_for_target_revalidation() {
    fn run_case(target_keeps_mesh: bool) {
        let cluster = MeshCluster::new();
        let sw1 = cluster.spawn_switch(1, 1);
        let sw2 = cluster.spawn_switch(2, 1);
        let sw3 = cluster.spawn_switch(3, 1);

        let mesh = MeshSet::new(&[MESH_ID_BIT | 77]).unwrap();
        let job_moving = JobId::new(1, 100);
        let job_peer = JobId::new(1, 200);

        let (ip_moving, warden_moving1) = cluster.register(&sw1, job_moving, 1, 20, mesh);
        let (ip_peer, warden_peer) = cluster.register(&sw3, job_peer, 1, 10, mesh);

        // Warm up sw3's location cache so it holds a stale entry pointing to sw1.
        send_udp_v6(&warden_peer, ip_peer, ip_moving, b"warmup-before-move");
        let mut warmup = None;
        poll_until("warmup mesh frame on sw1", &[&sw3, &sw1], || {
            warmup = recv_one(&warden_moving1);
            warmup.is_some()
        });
        assert!(warmup.unwrap().payload.ends_with(b"warmup-before-move"));
        assert_eq!(
            sw3.cached_location(job_moving)
                .expect("sw3 cached job_moving at sw1")
                .worker_id,
            sw1.worker_id()
        );

        // Move job_moving from sw1 to sw2 at PlacementEpoch(2).
        let target_meshes = if target_keeps_mesh {
            mesh
        } else {
            MeshSet::EMPTY
        };
        sw2.prepare_move_in(
            job_moving,
            PlacementEpoch(2),
            20,
            0,
            target_meshes,
            Some(sw1.local_tunnel_addr()),
        )
        .expect("prepare_move_in on sw2");
        let move_out = sw1
            .begin_move_out(
                job_moving,
                0,
                sw2.worker_id(),
                sw2.local_tunnel_addr(),
                sw2.region_id(),
                PlacementEpoch(2),
            )
            .expect("begin_move_out on sw1");

        let (port_moving2, warden_moving2) = InMemoryNicPort::pair(256);
        let summary = sw2
            .attach_moved_sandbox(SandboxRegistration {
                job_id: job_moving,
                tenant_id: 1,
                network_id: 20,
                epoch: PlacementEpoch(2),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_moving2),
                imported_state: Some(rvisor_worker_switch::ImportedSandboxState::SealedToken(
                    move_out.sealed_state_token,
                )),
            })
            .expect("attach_moved_sandbox on sw2");
        assert_eq!(summary.delivered_buffered_frames, 0);
        assert_eq!(sw2.mesh_memberships(job_moving), Some(target_meshes));

        // Peer on sw3 still has sw1 cached; sw3 sends over the tunnel to sw1, and sw1
        // forwards the straggler to sw2 via process_tunnel_datagram Case C preserving
        // header.network_id = mesh_id (NOT rewriting it to moving.network_id = 20).
        send_udp_v6(&warden_peer, ip_peer, ip_moving, b"remote-straggler-mesh");

        if target_keeps_mesh {
            let mut got = None;
            poll_until(
                "remote straggler mesh delivery on sw2",
                &[&sw3, &sw1, &sw2],
                || {
                    got = recv_one(&warden_moving2);
                    got.is_some()
                },
            );
            assert!(got.unwrap().payload.ends_with(b"remote-straggler-mesh"));
            assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);
            assert_eq!(sw2.stats().cross_tenant_drops, 0);
        } else {
            // If sw1 had rewritten data_network_id to home network 20, sw2 would accept and
            // deliver this frame instead of dropping it with cross_tenant_drops += 1.
            poll_until(
                "remote straggler mesh drop on sw2",
                &[&sw3, &sw1, &sw2],
                || sw2.stats().cross_tenant_drops == 1,
            );
            assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);
            assert!(recv_one(&warden_moving2).is_none());
        }
    }

    run_case(true);
    run_case(false);
}

#[test]
fn pending_move_in_drops_unshared_mesh_frame_without_buffering() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh_old = MeshSet::new(&[MESH_ID_BIT | 61]).unwrap();
    let mesh_new = MeshSet::new(&[MESH_ID_BIT | 60]).unwrap();
    let job_peer = JobId::new(1, 10);
    let job_target = JobId::new(1, 20);

    let (ip_peer, warden_peer) = cluster.register(&sw1, job_peer, 1, 10, mesh_old);
    let (ip_target, _warden_target1) = cluster.register(&sw1, job_target, 1, 20, mesh_old);

    // Prepare move-in on sw2 with a different mesh set (does NOT contain mesh_old).
    sw2.prepare_move_in(
        job_target,
        PlacementEpoch(2),
        20,
        0,
        mesh_new,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in");
    let move_out = sw1
        .begin_move_out(
            job_target,
            0,
            sw2.worker_id(),
            sw2.local_tunnel_addr(),
            sw2.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin_move_out");

    // Peer sends a frame carrying mesh_old to sw2's pending_move_in slot.
    send_udp_v6(&warden_peer, ip_peer, ip_target, b"unshared-mesh-pending");
    poll_until("pending_move_in cross-tenant drop", &[&sw1, &sw2], || {
        sw2.stats().cross_tenant_drops == 1
    });
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);
    assert_eq!(sw2.stats().move_in_buffered_frames, 0);

    let (port_target2, warden_target2) = InMemoryNicPort::pair(256);
    let summary = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: job_target,
            tenant_id: 1,
            network_id: 20,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port_target2),
            imported_state: Some(rvisor_worker_switch::ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox");
    assert_eq!(summary.delivered_buffered_frames, 0);
    assert_eq!(sw2.mesh_memberships(job_target), Some(mesh_new));
    assert!(recv_one(&warden_target2).is_none());
}

#[test]
fn same_home_network_with_shared_mesh_keeps_mesh_counter_zero() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 88]).unwrap();
    let (ip_a, warden_a) = cluster.register(&sw1, JobId::new(1, 1), 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register(&sw1, JobId::new(1, 2), 1, 10, mesh);
    let (ip_c, warden_c) = cluster.register(&sw2, JobId::new(1, 3), 1, 10, mesh);

    // Same-switch exchange on identical home network uses direct fast path.
    send_udp_v6(&warden_a, ip_a, ip_b, b"same-home-local");
    send_udp_v6(&warden_b, ip_b, ip_a, b"same-home-reply");
    sw1.poll_once();
    assert!(
        recv_one(&warden_b)
            .expect("B receives local frame")
            .payload
            .ends_with(b"same-home-local")
    );
    assert!(
        recv_one(&warden_a)
            .expect("A receives local reply")
            .payload
            .ends_with(b"same-home-reply")
    );
    assert_eq!(sw1.stats().local_forwarded_frames, 2);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw1.stats().cross_tenant_drops, 0);

    // Cross-switch exchange on identical home network also uses direct home-network path.
    send_udp_v6(&warden_a, ip_a, ip_c, b"same-home-tunnel");
    let mut got_c = None;
    poll_until("same-home tunnel delivery", &[&sw1, &sw2], || {
        got_c = recv_one(&warden_c);
        got_c.is_some()
    });
    assert!(got_c.unwrap().payload.ends_with(b"same-home-tunnel"));
    assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw2.stats().cross_tenant_drops, 0);
}

#[test]
fn shared_mesh_isolates_different_tenants_on_one_switch_and_across_tunnel() {
    let mesh = MeshSet::new(&[MESH_ID_BIT | 91]).unwrap();

    // 1. One switch: different tenants, different home networks, same mesh id -> blocked.
    {
        let cluster = MeshCluster::new();
        let sw = cluster.spawn_switch(1, 1);

        let (ip_a, warden_a) = cluster.register(&sw, JobId::new(1, 1), 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register(&sw, JobId::new(1, 2), 2, 20, mesh);

        send_udp_v6(&warden_a, ip_a, ip_b, b"cross-tenant-local-ab");
        send_udp_v6(&warden_b, ip_b, ip_a, b"cross-tenant-local-ba");
        sw.poll_once();

        assert!(recv_one(&warden_b).is_none());
        assert!(recv_one(&warden_a).is_none());
        let st = sw.stats();
        assert_eq!(st.cross_tenant_drops, 2);
        assert_eq!(st.local_forwarded_frames, 0);
        assert_eq!(st.mesh_forwarded_frames, 0);
    }

    // Same pair on one switch with the same tenant -> reaches each other.
    {
        let cluster = MeshCluster::new();
        let sw = cluster.spawn_switch(1, 1);

        let (ip_a, warden_a) = cluster.register(&sw, JobId::new(1, 1), 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register(&sw, JobId::new(1, 2), 1, 20, mesh);

        send_udp_v6(&warden_a, ip_a, ip_b, b"same-tenant-local-ab");
        send_udp_v6(&warden_b, ip_b, ip_a, b"same-tenant-local-ba");
        sw.poll_once();

        assert!(
            recv_one(&warden_b)
                .expect("B must receive same-tenant mesh frame")
                .payload
                .ends_with(b"same-tenant-local-ab")
        );
        assert!(
            recv_one(&warden_a)
                .expect("A must receive same-tenant mesh reply")
                .payload
                .ends_with(b"same-tenant-local-ba")
        );
        let st = sw.stats();
        assert_eq!(st.cross_tenant_drops, 0);
        assert_eq!(st.local_forwarded_frames, 2);
        assert_eq!(st.mesh_forwarded_frames, 2);
    }

    // 2. Across two switches through the tunnel: different tenants, same mesh id -> frame never
    //    leaves the source switch.
    {
        let cluster = MeshCluster::new();
        let sw1 = cluster.spawn_switch(1, 1);
        let sw2 = cluster.spawn_switch(2, 1);

        let (ip_a, warden_a) = cluster.register(&sw1, JobId::new(1, 10), 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register(&sw2, JobId::new(1, 20), 2, 20, mesh);

        send_udp_v6(&warden_a, ip_a, ip_b, b"cross-tenant-tunnel-ab");
        sw1.poll_once();
        sw2.poll_once();
        assert_eq!(sw1.stats().cross_tenant_drops, 1);
        assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);
        assert!(recv_one(&warden_b).is_none());

        send_udp_v6(&warden_b, ip_b, ip_a, b"cross-tenant-tunnel-ba");
        sw2.poll_once();
        sw1.poll_once();
        assert_eq!(sw2.stats().cross_tenant_drops, 1);
        assert_eq!(sw2.stats().mesh_forwarded_frames, 0);
        assert_eq!(sw2.stats().tunnel_tx_datagrams, 0);
        assert_eq!(sw1.stats().tunnel_rx_datagrams, 0);
        assert!(recv_one(&warden_a).is_none());
    }

    // Same pair across two switches with the same tenant -> reaches each other through the tunnel.
    {
        let cluster = MeshCluster::new();
        let sw1 = cluster.spawn_switch(1, 1);
        let sw2 = cluster.spawn_switch(2, 1);

        let (ip_a, warden_a) = cluster.register(&sw1, JobId::new(1, 10), 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register(&sw2, JobId::new(1, 20), 1, 20, mesh);

        send_udp_v6(&warden_a, ip_a, ip_b, b"same-tenant-tunnel-ab");
        let mut got_b = None;
        poll_until("same-tenant tunnel delivery A->B", &[&sw1, &sw2], || {
            got_b = recv_one(&warden_b);
            got_b.is_some()
        });
        assert!(got_b.unwrap().payload.ends_with(b"same-tenant-tunnel-ab"));
        assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw1.stats().cross_tenant_drops, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);

        send_udp_v6(&warden_b, ip_b, ip_a, b"same-tenant-tunnel-ba");
        let mut got_a = None;
        poll_until("same-tenant tunnel delivery B->A", &[&sw1, &sw2], || {
            got_a = recv_one(&warden_a);
            got_a.is_some()
        });
        assert!(got_a.unwrap().payload.ends_with(b"same-tenant-tunnel-ba"));
        assert_eq!(sw2.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw2.stats().cross_tenant_drops, 0);
        assert_eq!(sw1.stats().tunnel_rx_datagrams, 1);
    }
}

#[test]
fn shared_mesh_cross_tenant_blocked_in_lookup_location_cache_and_moving_out() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 92]).unwrap();
    let job_a = JobId::new(1, 1);
    let (ip_a, warden_a) = cluster.register(&sw1, job_a, 1, 10, mesh);

    // Remote destination described ONLY by a LocationEntry whose tenant_id differs.
    let remote_job = JobId::new(2, 50);
    let remote_ip = sw1.address_config().sandbox_ipv6(remote_job);
    let remote_entry = LocationEntry {
        job_id: remote_job,
        worker_id: sw2.worker_id(),
        worker_addr: sw2.local_tunnel_addr(),
        region_id: sw2.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id: 2,
        environment_id: 0,
        network_id: 20,
        mesh_ids: mesh,
    };
    cluster.locations.upsert(remote_entry);
    assert!(sw1.cached_location(remote_job).is_none());

    // 1. Looked-up branch (cache miss -> LocationLookup): dropped at source and cached.
    send_udp_v6(&warden_a, ip_a, remote_ip, b"lookup-cross-tenant");
    sw1.poll_once();
    sw2.poll_once();
    assert_eq!(sw1.stats().cross_tenant_drops, 1);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);
    assert_eq!(sw1.cached_location(remote_job), Some(remote_entry));

    // 2. Location-cache branch (cache hit): remove from directory so lookup cannot succeed.
    cluster.locations.remove(remote_job);
    send_udp_v6(&warden_a, ip_a, remote_ip, b"cache-cross-tenant");
    sw1.poll_once();
    sw2.poll_once();
    assert_eq!(sw1.stats().cross_tenant_drops, 2);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);

    // 3. Moving-out branch: cross-tenant peer moving out on sw1 with same mesh id.
    let moving_job = JobId::new(1, 3);
    let (ip_moving, _warden_moving) = cluster.register(&sw1, moving_job, 2, 30, mesh);
    sw2.prepare_move_in(
        moving_job,
        PlacementEpoch(2),
        30,
        0,
        mesh,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in");
    sw1.begin_move_out(
        moving_job,
        0,
        sw2.worker_id(),
        sw2.local_tunnel_addr(),
        sw2.region_id(),
        PlacementEpoch(2),
    )
    .expect("begin_move_out");

    send_udp_v6(&warden_a, ip_a, ip_moving, b"moving-out-cross-tenant");
    sw1.poll_once();
    sw2.poll_once();
    assert_eq!(sw1.stats().cross_tenant_drops, 3);
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 0);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);
}

#[test]
fn mesh_dns_cross_tenant_peer_with_same_mesh_returns_unknown_negative_answer() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_id = MESH_ID_BIT | 300;
    let mesh = MeshSet::new(&[mesh_id]).unwrap();
    let job_a = JobId::new(3, 1);
    let job_same_tenant = JobId::new(3, 2);
    let job_other_local = JobId::new(3, 3);
    let job_other_remote = JobId::new(3, 4);

    let (ip_a, warden_a) = cluster.register(&sw, job_a, 1, 10, mesh);
    let (ip_same, _warden_same) = cluster.register(&sw, job_same_tenant, 1, 20, mesh);
    let (_ip_other_local, _warden_other) = cluster.register(&sw, job_other_local, 2, 30, mesh);
    cluster.locations.upsert(LocationEntry {
        job_id: job_other_remote,
        worker_id: 99,
        worker_addr: "127.0.0.1:45000".parse().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 2,
        environment_id: 0,
        network_id: 40,
        mesh_ids: mesh,
    });
    cluster
        .aliases
        .set_alias(2, 0, mesh_id, "other-db", job_other_local);

    let resp_unknown = query_dns_aaaa(&sw, &warden_a, ip_a, 1, "unknown.rvisor.internal");
    assert_eq!(resp_unknown.rcode(), RCODE_NXDOMAIN);
    assert!(resp_unknown.answers.is_empty());

    // Local peer in another tenant sharing the same mesh id gets the same negative answer.
    let other_local_name = format_sandbox_internal_name(job_other_local);
    let resp_other_local = query_dns_aaaa(&sw, &warden_a, ip_a, 2, &other_local_name);
    assert_eq!(resp_other_local.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_local.answers.len(), resp_unknown.answers.len());

    // Remote peer (LocationEntry-only) in another tenant sharing the same mesh id also gets NXDOMAIN.
    let other_remote_name = format_sandbox_internal_name(job_other_remote);
    let resp_other_remote = query_dns_aaaa(&sw, &warden_a, ip_a, 3, &other_remote_name);
    assert_eq!(resp_other_remote.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_remote.answers.len(), resp_unknown.answers.len());

    // Mesh alias under tenant 2 is invisible to tenant 1 even with the same mesh id.
    let resp_other_alias = query_dns_aaaa(&sw, &warden_a, ip_a, 4, "other-db.rvisor.internal");
    assert_eq!(resp_other_alias.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_alias.answers.len(), resp_unknown.answers.len());

    // Same-tenant peer sharing the mesh still resolves.
    let same_name = format_sandbox_internal_name(job_same_tenant);
    let resp_same = query_dns_aaaa(&sw, &warden_a, ip_a, 5, &same_name);
    assert_eq!(resp_same.rcode(), RCODE_NOERROR);
    assert_eq!(resp_same.answers.len(), 1);
    assert_eq!(resp_same.answers[0].rdata, ip_same.octets());
}

#[test]
fn cached_address_after_removal_same_switch() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 401]).unwrap();
    let job_a = JobId::new(4, 1);
    let job_b = JobId::new(4, 2);
    let (ip_a, warden_a) = cluster.register(&sw, job_a, 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register(&sw, job_b, 1, 20, mesh);

    // Positive: A resolves B's job-id name via switch DNS and caches the returned IPv6 address.
    let job_b_name = format_sandbox_internal_name(job_b);
    let resp_b = query_dns_aaaa(&sw, &warden_a, ip_a, 1, &job_b_name);
    let cached_ip_b = parse_single_aaaa_answer(&resp_b);
    assert_eq!(cached_ip_b, ip_b);

    // Positive: frames flow in both directions over the shared mesh.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"before-remove-ab");
    let mut got_b = None;
    poll_until("same-switch positive A->B delivery", &[&sw], || {
        got_b = recv_one(&warden_b);
        got_b.is_some()
    });
    assert!(got_b.unwrap().payload.ends_with(b"before-remove-ab"));

    send_udp_v6(&warden_b, ip_b, ip_a, b"before-remove-ba");
    let mut got_a = None;
    poll_until("same-switch positive B->A delivery", &[&sw], || {
        got_a = recv_one(&warden_a);
        got_a.is_some()
    });
    assert!(got_a.unwrap().payload.ends_with(b"before-remove-ba"));

    let st = sw.stats();
    assert_eq!(st.local_forwarded_frames, 2);
    assert_eq!(st.mesh_forwarded_frames, 2);
    assert_eq!(st.cross_tenant_drops, 0);

    // Remove A's membership; A still holds B's cached IPv6 address.
    sw.set_mesh_memberships(job_a, 0, MeshSet::EMPTY).unwrap();

    // Negative: A -> cached_ip_b is dropped and counted in cross_tenant_drops.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"after-remove-ab");
    poll_until("same-switch A->B cross_tenant_drops", &[&sw], || {
        sw.stats().cross_tenant_drops == 1
    });
    assert!(recv_one(&warden_b).is_none());

    // Negative: B -> A is dropped as well.
    send_udp_v6(&warden_b, ip_b, ip_a, b"after-remove-ba");
    poll_until("same-switch B->A cross_tenant_drops", &[&sw], || {
        sw.stats().cross_tenant_drops == 2
    });
    assert!(recv_one(&warden_a).is_none());

    let st = sw.stats();
    assert_eq!(st.local_forwarded_frames, 2);
    assert_eq!(st.mesh_forwarded_frames, 2);
    assert_eq!(st.cross_tenant_drops, 2);

    // Negative DNS: querying B's name matches a nonexistent name byte-for-byte apart from txid
    // and echoed question name.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unknown_wire, unknown_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 2, unknown_name);
    let (b_after_wire, b_after_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 3, &job_b_name);
    assert_same_negative_dns_reply(
        &job_b_name,
        &b_after_wire,
        &b_after_msg,
        unknown_name,
        &unknown_wire,
        &unknown_msg,
    );
}

#[test]
fn cached_address_after_removal_two_switches_source_side() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 402]).unwrap();
    let job_a = JobId::new(4, 10);
    let job_b = JobId::new(4, 20);
    let (ip_a, warden_a) = cluster.register(&sw1, job_a, 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register(&sw2, job_b, 1, 20, mesh);

    // Positive: A resolves B's job-id name on sw1 and caches the returned IPv6 address.
    let job_b_name = format_sandbox_internal_name(job_b);
    let resp_b = query_dns_aaaa(&sw1, &warden_a, ip_a, 1, &job_b_name);
    let cached_ip_b = parse_single_aaaa_answer(&resp_b);
    assert_eq!(cached_ip_b, ip_b);

    // Positive: A sends to cached_ip_b across the tunnel and B receives it on sw2.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"two-switch-before-remove");
    let mut got_b = None;
    poll_until("two-switch positive A->B delivery", &[&sw1, &sw2], || {
        got_b = recv_one(&warden_b);
        got_b.is_some()
    });
    assert!(
        got_b
            .unwrap()
            .payload
            .ends_with(b"two-switch-before-remove")
    );
    assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
    assert_eq!(sw1.stats().cross_tenant_drops, 0);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
    assert_eq!(sw2.stats().cross_tenant_drops, 0);
    assert!(sw1.cached_location(job_b).is_some());

    // Remove A's membership on sw1; sw1's location cache still holds B with the mesh.
    sw1.set_mesh_memberships(job_a, 0, MeshSet::EMPTY).unwrap();

    // Negative: A's frame to cached_ip_b is dropped at sw1 and never enters the tunnel.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"two-switch-after-remove");
    poll_until("source-side drop on sw1", &[&sw1, &sw2], || {
        sw1.stats().cross_tenant_drops == 1
    });
    sw2.poll_once();

    assert_eq!(sw1.stats().cross_tenant_drops, 1);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
    assert_eq!(sw2.stats().cross_tenant_drops, 0);
    assert!(recv_one(&warden_b).is_none());

    // Negative DNS on sw1: matches nonexistent name byte-for-byte apart from txid and qname.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unknown_wire, unknown_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 2, unknown_name);
    let (b_after_wire, b_after_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 3, &job_b_name);
    assert_same_negative_dns_reply(
        &job_b_name,
        &b_after_wire,
        &b_after_msg,
        unknown_name,
        &unknown_wire,
        &unknown_msg,
    );
}

#[test]
fn cached_address_after_removal_two_switches_stale_location_cache() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 403]).unwrap();
    let job_a = JobId::new(4, 30);
    let job_b = JobId::new(4, 40);
    let (ip_a, warden_a) = cluster.register(&sw1, job_a, 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register(&sw2, job_b, 1, 20, mesh);

    // Positive: A resolves B's name and sends once so sw1's location cache holds B with `mesh`.
    let job_b_name = format_sandbox_internal_name(job_b);
    let resp_b = query_dns_aaaa(&sw1, &warden_a, ip_a, 1, &job_b_name);
    let cached_ip_b = parse_single_aaaa_answer(&resp_b);
    assert_eq!(cached_ip_b, ip_b);

    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"stale-cache-warmup");
    let mut got_b = None;
    poll_until("stale-cache warmup delivery", &[&sw1, &sw2], || {
        got_b = recv_one(&warden_b);
        got_b.is_some()
    });
    assert!(got_b.unwrap().payload.ends_with(b"stale-cache-warmup"));
    assert_eq!(
        sw1.cached_location(job_b)
            .expect("sw1 must cache B's location")
            .mesh_ids,
        mesh
    );
    assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
    assert_eq!(sw2.stats().cross_tenant_drops, 0);

    // Remove B's membership on sw2 and update the location directory immediately (no meshes);
    // only sw1's location cache still holds the stale entry listing `mesh`.
    sw2.set_mesh_memberships(job_b, 0, MeshSet::EMPTY).unwrap();
    let updated_b = LocationEntry {
        job_id: job_b,
        worker_id: sw2.worker_id(),
        worker_addr: sw2.local_tunnel_addr(),
        region_id: sw2.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id: 1,
        environment_id: 0,
        network_id: 20,
        mesh_ids: MeshSet::EMPTY,
    };
    assert!(cluster.locations.upsert(updated_b));
    assert_eq!(
        sw1.cached_location(job_b)
            .expect("sw1 must still hold B's stale cached location")
            .mesh_ids,
        mesh
    );

    // This is the bound on staleness: the destination check holds at once, while the source check
    // holds after the location cache entry's lifetime.
    //
    // Phase 1 (stale location cache despite updated directory): sw1 forwards into the tunnel only
    // because of its cached entry, and sw2 drops immediately at destination re-validation and
    // delivers nothing.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"stale-cache-dest-drop");
    poll_until(
        "destination-side revalidation drop on sw2",
        &[&sw1, &sw2],
        || sw2.stats().cross_tenant_drops == 1,
    );
    assert_eq!(sw1.stats().mesh_forwarded_frames, 2);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 2);
    assert_eq!(sw1.stats().cross_tenant_drops, 0);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 2);
    assert_eq!(sw2.stats().cross_tenant_drops, 1);
    assert!(recv_one(&warden_b).is_none());

    // Phase 2 (cache TTL expiry alone): advance the ManualClock by sw1's location cache lifetime;
    // the stale cached entry expires without any further directory update.
    let ttl_ms = SwitchConfig::new(1, 1, cluster.inter_region_key, cluster.policy_token_key)
        .location_cache_ttl_ms;
    cluster.clock.advance_ms(ttl_ms);
    assert!(sw1.cached_location(job_b).is_none());

    // A's next frame triggers a fresh lookup on sw1, is dropped at the source, and never reaches
    // sw2.
    send_udp_v6(&warden_a, ip_a, cached_ip_b, b"expired-cache-source-drop");
    poll_until(
        "source-side drop on sw1 after cache expiry",
        &[&sw1, &sw2],
        || sw1.stats().cross_tenant_drops == 1,
    );
    sw2.poll_once();

    assert_eq!(sw1.stats().cross_tenant_drops, 1);
    assert_eq!(sw1.stats().mesh_forwarded_frames, 2);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 2);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 2);
    assert_eq!(sw2.stats().cross_tenant_drops, 1);
    assert!(recv_one(&warden_b).is_none());
    assert_eq!(sw1.cached_location(job_b), Some(updated_b));

    // After cache expiry, DNS on sw1 for B's job-id name is also negative.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unknown_wire, unknown_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 2, unknown_name);
    let (b_after_wire, b_after_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 3, &job_b_name);
    assert_same_negative_dns_reply(
        &job_b_name,
        &b_after_wire,
        &b_after_msg,
        unknown_name,
        &unknown_wire,
        &unknown_msg,
    );
}

#[test]
fn same_mesh_name_in_two_environments_is_two_meshes() {
    let tenant_id = 1u64;
    // Two environments ("backend" in dev vs "backend" in prod) in one tenant have distinct mesh
    // ids, both with bit 63 (MESH_ID_BIT) set and different low bits.
    let mesh_x = MESH_ID_BIT | 0x1001;
    let mesh_y = MESH_ID_BIT | 0x2002;
    let set_x = MeshSet::new(&[mesh_x]).unwrap();
    let set_y = MeshSet::new(&[mesh_y]).unwrap();

    // 1. One switch: A and C in X, B in Y, all with different home networks.
    {
        let cluster = MeshCluster::new();
        let sw = cluster.spawn_switch(1, 1);

        let job_a = JobId::new(5, 1);
        let job_b = JobId::new(5, 2);
        let job_c = JobId::new(5, 3);
        let (ip_a, warden_a) = cluster.register(&sw, job_a, tenant_id, 10, set_x);
        let (ip_b, warden_b) = cluster.register(&sw, job_b, tenant_id, 20, set_y);
        let (ip_c, warden_c) = cluster.register(&sw, job_c, tenant_id, 30, set_x);

        cluster.aliases.set_alias(tenant_id, 0, mesh_x, "db", job_c);
        cluster.aliases.set_alias(tenant_id, 0, mesh_y, "db", job_b);
        cluster
            .aliases
            .set_alias(tenant_id, 0, mesh_y, "only-y", job_b);

        // Positive DNS: A's `db` resolves to C; A resolves C's job-id; B's `db` and `only-y`
        // resolve to B.
        let resp_a_db = query_dns_aaaa(&sw, &warden_a, ip_a, 1, "db.rvisor.internal");
        assert_eq!(parse_single_aaaa_answer(&resp_a_db), ip_c);

        let job_c_name = format_sandbox_internal_name(job_c);
        let resp_a_c = query_dns_aaaa(&sw, &warden_a, ip_a, 2, &job_c_name);
        assert_eq!(parse_single_aaaa_answer(&resp_a_c), ip_c);

        let resp_b_db = query_dns_aaaa(&sw, &warden_b, ip_b, 3, "db.rvisor.internal");
        let b_db_ip = parse_single_aaaa_answer(&resp_b_db);
        assert_eq!(b_db_ip, ip_b);
        assert_ne!(b_db_ip, ip_c);

        let resp_b_only_y = query_dns_aaaa(&sw, &warden_b, ip_b, 4, "only-y.rvisor.internal");
        assert_eq!(parse_single_aaaa_answer(&resp_b_only_y), ip_b);

        // Positive data path: A reaches C on X.
        send_udp_v6(&warden_a, ip_a, ip_c, b"env-one-sw-a-to-c");
        let mut got_c = None;
        poll_until("one-switch A->C delivery", &[&sw], || {
            got_c = recv_one(&warden_c);
            got_c.is_some()
        });
        assert!(got_c.unwrap().payload.ends_with(b"env-one-sw-a-to-c"));
        assert_eq!(sw.stats().local_forwarded_frames, 1);
        assert_eq!(sw.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw.stats().cross_tenant_drops, 0);

        // Negative data path: A does not reach B (different mesh Y).
        send_udp_v6(&warden_a, ip_a, ip_b, b"env-one-sw-a-to-b-denied");
        poll_until("one-switch A->B cross_tenant_drops", &[&sw], || {
            sw.stats().cross_tenant_drops == 1
        });
        assert!(recv_one(&warden_b).is_none());
        assert_eq!(sw.stats().local_forwarded_frames, 1);
        assert_eq!(sw.stats().mesh_forwarded_frames, 1);

        // Negative DNS: A's queries for B's job-id name and for Y-only alias `only-y` match a
        // nonexistent name.
        let job_b_name = format_sandbox_internal_name(job_b);
        let unknown_name = "does-not-exist.rvisor.internal";
        let (unknown_wire, unknown_msg) =
            query_dns_aaaa_wire(&sw, &warden_a, ip_a, 5, unknown_name);
        let (b_wire, b_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 6, &job_b_name);
        assert_same_negative_dns_reply(
            &job_b_name,
            &b_wire,
            &b_msg,
            unknown_name,
            &unknown_wire,
            &unknown_msg,
        );
        let only_y_name = "only-y.rvisor.internal";
        let (only_y_wire, only_y_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 7, only_y_name);
        assert_same_negative_dns_reply(
            only_y_name,
            &only_y_wire,
            &only_y_msg,
            unknown_name,
            &unknown_wire,
            &unknown_msg,
        );
    }

    // 2. Two switches: A on switch 1; B and C on switch 2.
    {
        let cluster = MeshCluster::new();
        let sw1 = cluster.spawn_switch(1, 1);
        let sw2 = cluster.spawn_switch(2, 1);

        let job_a = JobId::new(5, 11);
        let job_b = JobId::new(5, 12);
        let job_c = JobId::new(5, 13);
        let (ip_a, warden_a) = cluster.register(&sw1, job_a, tenant_id, 10, set_x);
        let (ip_b, warden_b) = cluster.register(&sw2, job_b, tenant_id, 20, set_y);
        let (ip_c, warden_c) = cluster.register(&sw2, job_c, tenant_id, 30, set_x);

        cluster.aliases.set_alias(tenant_id, 0, mesh_x, "db", job_c);
        cluster.aliases.set_alias(tenant_id, 0, mesh_y, "db", job_b);
        cluster
            .aliases
            .set_alias(tenant_id, 0, mesh_y, "only-y", job_b);

        // Positive DNS across two switches.
        let resp_a_db = query_dns_aaaa(&sw1, &warden_a, ip_a, 1, "db.rvisor.internal");
        assert_eq!(parse_single_aaaa_answer(&resp_a_db), ip_c);

        let job_c_name = format_sandbox_internal_name(job_c);
        let resp_a_c = query_dns_aaaa(&sw1, &warden_a, ip_a, 2, &job_c_name);
        assert_eq!(parse_single_aaaa_answer(&resp_a_c), ip_c);

        let resp_b_db = query_dns_aaaa(&sw2, &warden_b, ip_b, 3, "db.rvisor.internal");
        let b_db_ip = parse_single_aaaa_answer(&resp_b_db);
        assert_eq!(b_db_ip, ip_b);
        assert_ne!(b_db_ip, ip_c);

        let resp_b_only_y = query_dns_aaaa(&sw2, &warden_b, ip_b, 4, "only-y.rvisor.internal");
        assert_eq!(parse_single_aaaa_answer(&resp_b_only_y), ip_b);

        // Positive two-switch data path: A on sw1 reaches C on sw2 via mesh X.
        send_udp_v6(&warden_a, ip_a, ip_c, b"env-two-sw-a-to-c");
        let mut got_c = None;
        poll_until("two-switch A->C delivery", &[&sw1, &sw2], || {
            got_c = recv_one(&warden_c);
            got_c.is_some()
        });
        assert!(got_c.unwrap().payload.ends_with(b"env-two-sw-a-to-c"));
        assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
        assert_eq!(sw1.stats().cross_tenant_drops, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
        assert_eq!(sw2.stats().cross_tenant_drops, 0);

        // Negative two-switch source-side data path: A -> B is dropped at sw1 and never enters the
        // tunnel.
        send_udp_v6(&warden_a, ip_a, ip_b, b"env-two-sw-a-to-b-denied");
        poll_until("two-switch A->B drop on sw1", &[&sw1, &sw2], || {
            sw1.stats().cross_tenant_drops == 1
        });
        sw2.poll_once();
        assert_eq!(sw1.stats().cross_tenant_drops, 1);
        assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
        assert_eq!(sw2.stats().cross_tenant_drops, 0);
        assert!(recv_one(&warden_b).is_none());

        // Negative DNS on sw1: A's queries for B's job-id name and for Y-only alias `only-y`
        // match a nonexistent name.
        let job_b_name = format_sandbox_internal_name(job_b);
        let unknown_name = "does-not-exist.rvisor.internal";
        let (unknown_wire, unknown_msg) =
            query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 5, unknown_name);
        let (b_wire, b_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 6, &job_b_name);
        assert_same_negative_dns_reply(
            &job_b_name,
            &b_wire,
            &b_msg,
            unknown_name,
            &unknown_wire,
            &unknown_msg,
        );
        let only_y_name = "only-y.rvisor.internal";
        let (only_y_wire, only_y_msg) = query_dns_aaaa_wire(&sw1, &warden_a, ip_a, 7, only_y_name);
        assert_same_negative_dns_reply(
            only_y_name,
            &only_y_wire,
            &only_y_msg,
            unknown_name,
            &unknown_wire,
            &unknown_msg,
        );

        // Destination re-validation for a forged/stale tunnel datagram arriving at sw2 for B.
        let raw_peer = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral UDP socket");
        let tunnel_crypto = TunnelCrypto {
            inter_region_key: cluster.inter_region_key,
            inter_region_key_id: 0,
            intra_region_key: None,
        };
        let nonce_gen = NonceGenerator::new();

        // Positive proof of tunnel-to-B delivery: a datagram carrying B's own mesh Y is delivered.
        let valid_payload = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"valid-mesh-y-tunnel");
        let valid_hdr = TunnelHeader::data(
            job_b,
            mesh_y,
            PlacementEpoch(1),
            1,
            1,
            TunnelFlags::NONE,
            valid_payload.len() as u32,
        );
        let valid_wire =
            encode_tunnel_datagram(valid_hdr, &valid_payload, &tunnel_crypto, &nonce_gen).unwrap();
        raw_peer
            .send_to(&valid_wire, sw2.local_tunnel_addr())
            .expect("send valid mesh_y tunnel datagram");
        let mut got_b = None;
        poll_until("positive tunnel delivery to B on mesh_y", &[&sw2], || {
            got_b = recv_one(&warden_b);
            got_b.is_some()
        });
        assert!(got_b.unwrap().payload.ends_with(b"valid-mesh-y-tunnel"));
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 2);
        assert_eq!(sw2.stats().cross_tenant_drops, 0);

        // Negative: a forged/stale datagram for B carrying mesh X (the other environment's mesh)
        // is dropped at sw2's destination re-validation and not delivered.
        let forged_payload =
            build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"forged-mesh-x-to-mesh-y");
        let forged_hdr = TunnelHeader::data(
            job_b,
            mesh_x,
            PlacementEpoch(1),
            1,
            1,
            TunnelFlags::NONE,
            forged_payload.len() as u32,
        );
        let forged_wire =
            encode_tunnel_datagram(forged_hdr, &forged_payload, &tunnel_crypto, &nonce_gen)
                .unwrap();
        raw_peer
            .send_to(&forged_wire, sw2.local_tunnel_addr())
            .expect("send forged mesh_x tunnel datagram");
        poll_until(
            "destination cross_tenant_drops for forged mesh_x",
            &[&sw2],
            || sw2.stats().cross_tenant_drops == 1,
        );
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 3);
        assert_eq!(sw2.stats().cross_tenant_drops, 1);
        assert!(recv_one(&warden_b).is_none());
    }
}

#[test]
fn partial_removal_keeps_the_remaining_mesh_and_hides_the_removed_meshs_alias() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let tenant_id = 1u64;
    let mesh_x = MESH_ID_BIT | 0x5001;
    let mesh_y = MESH_ID_BIT | 0x5002;
    let set_xy = MeshSet::new(&[mesh_x, mesh_y]).unwrap();
    let set_x = MeshSet::new(&[mesh_x]).unwrap();
    let set_y = MeshSet::new(&[mesh_y]).unwrap();

    let job_a = JobId::new(6, 1);
    let job_p = JobId::new(6, 2);
    let job_q = JobId::new(6, 3);
    let (ip_a, warden_a) = cluster.register(&sw, job_a, tenant_id, 10, set_xy);
    let (ip_p, warden_p) = cluster.register(&sw, job_p, tenant_id, 20, set_x);
    let (ip_q, warden_q) = cluster.register(&sw, job_q, tenant_id, 30, set_y);

    cluster.aliases.set_alias(tenant_id, 0, mesh_x, "px", job_p);
    cluster.aliases.set_alias(tenant_id, 0, mesh_y, "qy", job_q);

    let job_p_name = format_sandbox_internal_name(job_p);
    let job_q_name = format_sandbox_internal_name(job_q);

    // Positive DNS: A resolves both aliases and both job-id names, caching P's and Q's addresses.
    let cached_ip_p = parse_single_aaaa_answer(&query_dns_aaaa(
        &sw,
        &warden_a,
        ip_a,
        1,
        "px.rvisor.internal",
    ));
    assert_eq!(cached_ip_p, ip_p);

    let cached_ip_q = parse_single_aaaa_answer(&query_dns_aaaa(
        &sw,
        &warden_a,
        ip_a,
        2,
        "qy.rvisor.internal",
    ));
    assert_eq!(cached_ip_q, ip_q);

    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(&sw, &warden_a, ip_a, 3, &job_p_name)),
        ip_p
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(&sw, &warden_a, ip_a, 4, &job_q_name)),
        ip_q
    );

    // Positive data path: A <-> P on mesh X and A -> Q on mesh Y.
    send_udp_v6(&warden_a, ip_a, cached_ip_p, b"partial-before-a-to-p");
    let mut got_p = None;
    poll_until("positive A->P delivery on mesh X", &[&sw], || {
        got_p = recv_one(&warden_p);
        got_p.is_some()
    });
    assert!(got_p.unwrap().payload.ends_with(b"partial-before-a-to-p"));

    send_udp_v6(&warden_p, ip_p, ip_a, b"partial-before-p-to-a");
    let mut got_a = None;
    poll_until("positive P->A delivery on mesh X", &[&sw], || {
        got_a = recv_one(&warden_a);
        got_a.is_some()
    });
    assert!(got_a.unwrap().payload.ends_with(b"partial-before-p-to-a"));

    send_udp_v6(&warden_a, ip_a, cached_ip_q, b"partial-before-a-to-q");
    let mut got_q = None;
    poll_until("positive A->Q delivery on mesh Y", &[&sw], || {
        got_q = recv_one(&warden_q);
        got_q.is_some()
    });
    assert!(got_q.unwrap().payload.ends_with(b"partial-before-a-to-q"));

    let st = sw.stats();
    assert_eq!(st.local_forwarded_frames, 3);
    assert_eq!(st.mesh_forwarded_frames, 3);
    assert_eq!(st.cross_tenant_drops, 0);

    // Partial removal: remove mesh X from A while keeping mesh Y.
    sw.set_mesh_memberships(job_a, 0, set_y).unwrap();
    assert_eq!(sw.mesh_memberships(job_a), Some(set_y));

    // Remaining mesh Y still works: A reaches Q and resolves `qy` and Q's job-id name.
    send_udp_v6(&warden_a, ip_a, cached_ip_q, b"partial-after-a-to-q");
    let mut got_q_after = None;
    poll_until("post-removal A->Q delivery on mesh Y", &[&sw], || {
        got_q_after = recv_one(&warden_q);
        got_q_after.is_some()
    });
    assert!(
        got_q_after
            .unwrap()
            .payload
            .ends_with(b"partial-after-a-to-q")
    );
    assert_eq!(sw.stats().local_forwarded_frames, 4);
    assert_eq!(sw.stats().mesh_forwarded_frames, 4);
    assert_eq!(sw.stats().cross_tenant_drops, 0);

    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_a,
            ip_a,
            5,
            "qy.rvisor.internal"
        )),
        ip_q
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(&sw, &warden_a, ip_a, 6, &job_q_name)),
        ip_q
    );

    // Removed mesh X is blocked in both directions: A -> cached_ip_p and P -> A are dropped.
    send_udp_v6(&warden_a, ip_a, cached_ip_p, b"partial-after-a-to-p-denied");
    poll_until("post-removal A->P cross_tenant_drops", &[&sw], || {
        sw.stats().cross_tenant_drops == 1
    });
    assert!(recv_one(&warden_p).is_none());

    send_udp_v6(&warden_p, ip_p, ip_a, b"partial-after-p-to-a-denied");
    poll_until("post-removal P->A cross_tenant_drops", &[&sw], || {
        sw.stats().cross_tenant_drops == 2
    });
    assert!(recv_one(&warden_a).is_none());

    let st = sw.stats();
    assert_eq!(st.local_forwarded_frames, 4);
    assert_eq!(st.mesh_forwarded_frames, 4);
    assert_eq!(st.cross_tenant_drops, 2);

    // Removed mesh X's alias `px` and P's job-id name match a nonexistent name byte-for-byte
    // apart from txid and echoed question name.
    let unknown_name = "does-not-exist.rvisor.internal";
    let px_name = "px.rvisor.internal";
    let (unknown_wire, unknown_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 7, unknown_name);
    let (px_wire, px_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 8, px_name);
    assert_same_negative_dns_reply(
        px_name,
        &px_wire,
        &px_msg,
        unknown_name,
        &unknown_wire,
        &unknown_msg,
    );
    let (p_id_wire, p_id_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 9, &job_p_name);
    assert_same_negative_dns_reply(
        &job_p_name,
        &p_id_wire,
        &p_id_msg,
        unknown_name,
        &unknown_wire,
        &unknown_msg,
    );
}

#[test]
fn shared_mesh_isolates_different_environments_of_one_tenant() {
    let tenant_id = 1u64;
    let mesh_id = MESH_ID_BIT | 0x6001;
    let mesh = MeshSet::new(&[mesh_id]).unwrap();

    // 1. One switch: same tenant, same mesh id, environments 1 and 2.
    {
        let cluster = MeshCluster::new();
        let sw = cluster.spawn_switch(1, 1);

        let job_a = JobId::new(7, 1);
        let job_b = JobId::new(7, 2);
        let (ip_a, warden_a) = cluster.register_in_env(&sw, job_a, tenant_id, 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register_in_env(&sw, job_b, tenant_id, 2, 20, mesh);

        assert_eq!(sw.environment_id(job_a), Some(1));
        assert_eq!(sw.environment_id(job_b), Some(2));

        cluster
            .aliases
            .set_alias(tenant_id, 1, mesh_id, "svc-a", job_a);
        cluster
            .aliases
            .set_alias(tenant_id, 2, mesh_id, "svc-b", job_b);

        // Negative data path: no delivery either way; isolation counter moves for each frame.
        send_udp_v6(&warden_a, ip_a, ip_b, b"diff-env-local-ab");
        poll_until("one-switch diff-env A->B drop", &[&sw], || {
            sw.stats().cross_tenant_drops == 1
        });
        assert!(recv_one(&warden_b).is_none());

        send_udp_v6(&warden_b, ip_b, ip_a, b"diff-env-local-ba");
        poll_until("one-switch diff-env B->A drop", &[&sw], || {
            sw.stats().cross_tenant_drops == 2
        });
        assert!(recv_one(&warden_a).is_none());

        let st = sw.stats();
        assert_eq!(st.cross_tenant_drops, 2);
        assert_eq!(st.local_forwarded_frames, 0);
        assert_eq!(st.mesh_forwarded_frames, 0);

        // Negative DNS with byte parity: job-id name and mesh alias across environments match
        // a nonexistent name byte-for-byte (apart from txid and echoed question name).
        let unknown_name = "does-not-exist.rvisor.internal";
        let job_b_name = format_sandbox_internal_name(job_b);
        let (unknown_a_wire, unknown_a_msg) =
            query_dns_aaaa_wire(&sw, &warden_a, ip_a, 1, unknown_name);
        let (b_id_wire, b_id_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 2, &job_b_name);
        assert_same_negative_dns_reply(
            &job_b_name,
            &b_id_wire,
            &b_id_msg,
            unknown_name,
            &unknown_a_wire,
            &unknown_a_msg,
        );
        let svc_b_name = "svc-b.rvisor.internal";
        let (svc_b_wire, svc_b_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 3, svc_b_name);
        assert_same_negative_dns_reply(
            svc_b_name,
            &svc_b_wire,
            &svc_b_msg,
            unknown_name,
            &unknown_a_wire,
            &unknown_a_msg,
        );

        // Put both in environment 1 -> delivery and DNS now succeed (proving the wiring).
        sw.set_mesh_memberships(job_b, 1, mesh).unwrap();
        assert_eq!(sw.environment_id(job_b), Some(1));

        assert_eq!(
            parse_single_aaaa_answer(&query_dns_aaaa(&sw, &warden_a, ip_a, 4, &job_b_name)),
            ip_b
        );
        assert_eq!(
            parse_single_aaaa_answer(&query_dns_aaaa(
                &sw,
                &warden_b,
                ip_b,
                5,
                "svc-a.rvisor.internal"
            )),
            ip_a
        );

        send_udp_v6(&warden_a, ip_a, ip_b, b"same-env-local-ab");
        let mut got_b = None;
        poll_until("one-switch same-env A->B delivery", &[&sw], || {
            got_b = recv_one(&warden_b);
            got_b.is_some()
        });
        assert!(got_b.unwrap().payload.ends_with(b"same-env-local-ab"));

        send_udp_v6(&warden_b, ip_b, ip_a, b"same-env-local-ba");
        let mut got_a = None;
        poll_until("one-switch same-env B->A delivery", &[&sw], || {
            got_a = recv_one(&warden_a);
            got_a.is_some()
        });
        assert!(got_a.unwrap().payload.ends_with(b"same-env-local-ba"));

        let st = sw.stats();
        assert_eq!(st.local_forwarded_frames, 2);
        assert_eq!(st.mesh_forwarded_frames, 2);
        assert_eq!(st.cross_tenant_drops, 2);
    }

    // 2. Two switches: dropped at the SOURCE on looked-up, cached, and moving-out branches
    //    (nothing leaves sw1), then put both in environment 1 and prove delivery.
    {
        let cluster = MeshCluster::new();
        let sw1 = cluster.spawn_switch(1, 1);
        let sw2 = cluster.spawn_switch(2, 1);

        let job_a = JobId::new(7, 10);
        let job_b = JobId::new(7, 20);
        let (ip_a, warden_a) = cluster.register_in_env(&sw1, job_a, tenant_id, 1, 10, mesh);
        let (ip_b, warden_b) = cluster.register_in_env(&sw2, job_b, tenant_id, 2, 20, mesh);
        assert!(sw1.cached_location(job_b).is_none());

        // 2a. Looked-up branch (cache miss -> LocationLookup): dropped at sw1 and cached.
        send_udp_v6(&warden_a, ip_a, ip_b, b"lookup-diff-env");
        poll_until("two-switch looked-up diff-env drop", &[&sw1, &sw2], || {
            sw1.stats().cross_tenant_drops == 1
        });
        sw2.poll_once();
        assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);
        assert!(recv_one(&warden_b).is_none());
        let cached_b = sw1
            .cached_location(job_b)
            .expect("sw1 must cache B's location after lookup");
        assert_eq!(cached_b.environment_id, 2);

        // 2b. Cached branch (cache hit): remove from directory so lookup cannot succeed.
        cluster.locations.remove(job_b);
        send_udp_v6(&warden_a, ip_a, ip_b, b"cache-diff-env");
        poll_until("two-switch cached diff-env drop", &[&sw1, &sw2], || {
            sw1.stats().cross_tenant_drops == 2
        });
        sw2.poll_once();
        assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);
        assert!(recv_one(&warden_b).is_none());

        // 2c. Moving-out branch: peer in env 2 moving out of sw1 with the same tenant & mesh id.
        let moving_job = JobId::new(7, 30);
        let (ip_moving, _warden_moving) =
            cluster.register_in_env(&sw1, moving_job, tenant_id, 2, 30, mesh);
        sw2.prepare_move_in(
            moving_job,
            PlacementEpoch(2),
            30,
            2,
            mesh,
            Some(sw1.local_tunnel_addr()),
        )
        .expect("prepare_move_in");
        sw1.begin_move_out(
            moving_job,
            0,
            sw2.worker_id(),
            sw2.local_tunnel_addr(),
            sw2.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin_move_out");

        send_udp_v6(&warden_a, ip_a, ip_moving, b"moving-out-diff-env");
        poll_until("two-switch moving-out diff-env drop", &[&sw1, &sw2], || {
            sw1.stats().cross_tenant_drops == 3
        });
        sw2.poll_once();
        assert_eq!(sw1.stats().move_out_stragglers_forwarded, 0);
        assert_eq!(sw1.stats().mesh_forwarded_frames, 0);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 0);

        // 2d. Put both A and B in environment 1, expire sw1's stale cache entry, and show delivery
        //     across the tunnel in both directions to prove the wiring.
        sw2.set_mesh_memberships(job_b, 1, mesh).unwrap();
        cluster.locations.upsert(LocationEntry {
            job_id: job_b,
            worker_id: sw2.worker_id(),
            worker_addr: sw2.local_tunnel_addr(),
            region_id: sw2.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id: 1,
            network_id: 20,
            mesh_ids: mesh,
        });
        let ttl_ms = SwitchConfig::new(1, 1, cluster.inter_region_key, cluster.policy_token_key)
            .location_cache_ttl_ms;
        cluster.clock.advance_ms(ttl_ms);
        assert!(sw1.cached_location(job_b).is_none());

        send_udp_v6(&warden_a, ip_a, ip_b, b"same-env-tunnel-ab");
        let mut got_b = None;
        poll_until("two-switch same-env A->B delivery", &[&sw1, &sw2], || {
            got_b = recv_one(&warden_b);
            got_b.is_some()
        });
        assert!(got_b.unwrap().payload.ends_with(b"same-env-tunnel-ab"));
        assert_eq!(sw1.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw1.stats().tunnel_tx_datagrams, 1);
        assert_eq!(sw2.stats().tunnel_rx_datagrams, 1);
        assert_eq!(sw1.cached_location(job_b).unwrap().environment_id, 1);

        send_udp_v6(&warden_b, ip_b, ip_a, b"same-env-tunnel-ba");
        let mut got_a = None;
        poll_until("two-switch same-env B->A delivery", &[&sw1, &sw2], || {
            got_a = recv_one(&warden_a);
            got_a.is_some()
        });
        assert!(got_a.unwrap().payload.ends_with(b"same-env-tunnel-ba"));
        assert_eq!(sw2.stats().mesh_forwarded_frames, 1);
        assert_eq!(sw1.stats().tunnel_rx_datagrams, 1);
    }
}

#[test]
fn aliases_are_scoped_by_environment_for_mesh_and_home_network() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let tenant_id = 1u64;
    let mesh_id = MESH_ID_BIT | 0x6002;
    let mesh = MeshSet::new(&[mesh_id]).unwrap();
    let shared_home_net = 50u64;

    // Mesh peers: A in env 1, B in env 2, same tenant, same mesh id, different home networks.
    let job_a = JobId::new(8, 1);
    let job_b = JobId::new(8, 2);
    let (ip_a, warden_a) = cluster.register_in_env(&sw, job_a, tenant_id, 1, 10, mesh);
    let (ip_b, warden_b) = cluster.register_in_env(&sw, job_b, tenant_id, 2, 20, mesh);

    // Home-network peers: C in env 1, D in env 2, same tenant, same home network, no meshes.
    let job_c = JobId::new(8, 3);
    let job_d = JobId::new(8, 4);
    let (ip_c, warden_c) =
        cluster.register_in_env(&sw, job_c, tenant_id, 1, shared_home_net, MeshSet::EMPTY);
    let (ip_d, warden_d) =
        cluster.register_in_env(&sw, job_d, tenant_id, 2, shared_home_net, MeshSet::EMPTY);

    // Mesh aliases under env 1 and env 2.
    cluster
        .aliases
        .set_alias(tenant_id, 1, mesh_id, "only-env1", job_a);
    cluster
        .aliases
        .set_alias(tenant_id, 2, mesh_id, "only-env2", job_b);
    cluster
        .aliases
        .set_alias(tenant_id, 1, mesh_id, "shared-mesh-name", job_a);
    cluster
        .aliases
        .set_alias(tenant_id, 2, mesh_id, "shared-mesh-name", job_b);

    // Home-network aliases under env 1 and env 2.
    cluster
        .aliases
        .set_alias(tenant_id, 1, shared_home_net, "home-env1", job_c);
    cluster
        .aliases
        .set_alias(tenant_id, 2, shared_home_net, "home-env2", job_d);
    cluster
        .aliases
        .set_alias(tenant_id, 1, shared_home_net, "home-shared", job_c);
    cluster
        .aliases
        .set_alias(tenant_id, 2, shared_home_net, "home-shared", job_d);

    let unknown_name = "does-not-exist.rvisor.internal";

    // Positive mesh aliases in each asker's own environment.
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_a,
            ip_a,
            1,
            "only-env1.rvisor.internal"
        )),
        ip_a
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_a,
            ip_a,
            2,
            "shared-mesh-name.rvisor.internal"
        )),
        ip_a
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_b,
            ip_b,
            3,
            "only-env2.rvisor.internal"
        )),
        ip_b
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_b,
            ip_b,
            4,
            "shared-mesh-name.rvisor.internal"
        )),
        ip_b
    );

    // Negative mesh aliases across environments (both directions, byte-identical to unknown).
    let (unk_a_wire, unk_a_msg) = query_dns_aaaa_wire(&sw, &warden_a, ip_a, 5, unknown_name);
    let (m2_wire, m2_msg) =
        query_dns_aaaa_wire(&sw, &warden_a, ip_a, 6, "only-env2.rvisor.internal");
    assert_same_negative_dns_reply(
        "only-env2.rvisor.internal",
        &m2_wire,
        &m2_msg,
        unknown_name,
        &unk_a_wire,
        &unk_a_msg,
    );

    let (unk_b_wire, unk_b_msg) = query_dns_aaaa_wire(&sw, &warden_b, ip_b, 7, unknown_name);
    let (m1_wire, m1_msg) =
        query_dns_aaaa_wire(&sw, &warden_b, ip_b, 8, "only-env1.rvisor.internal");
    assert_same_negative_dns_reply(
        "only-env1.rvisor.internal",
        &m1_wire,
        &m1_msg,
        unknown_name,
        &unk_b_wire,
        &unk_b_msg,
    );

    // Positive home-network aliases in each asker's own environment.
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_c,
            ip_c,
            9,
            "home-env1.rvisor.internal"
        )),
        ip_c
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_c,
            ip_c,
            10,
            "home-shared.rvisor.internal"
        )),
        ip_c
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_d,
            ip_d,
            11,
            "home-env2.rvisor.internal"
        )),
        ip_d
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_d,
            ip_d,
            12,
            "home-shared.rvisor.internal"
        )),
        ip_d
    );

    // Negative home-network aliases across environments (both directions, byte-identical).
    let (unk_c_wire, unk_c_msg) = query_dns_aaaa_wire(&sw, &warden_c, ip_c, 13, unknown_name);
    let (h2_wire, h2_msg) =
        query_dns_aaaa_wire(&sw, &warden_c, ip_c, 14, "home-env2.rvisor.internal");
    assert_same_negative_dns_reply(
        "home-env2.rvisor.internal",
        &h2_wire,
        &h2_msg,
        unknown_name,
        &unk_c_wire,
        &unk_c_msg,
    );

    let (unk_d_wire, unk_d_msg) = query_dns_aaaa_wire(&sw, &warden_d, ip_d, 15, unknown_name);
    let (h1_wire, h1_msg) =
        query_dns_aaaa_wire(&sw, &warden_d, ip_d, 16, "home-env1.rvisor.internal");
    assert_same_negative_dns_reply(
        "home-env1.rvisor.internal",
        &h1_wire,
        &h1_msg,
        unknown_name,
        &unk_d_wire,
        &unk_d_msg,
    );

    // Removing an alias under env 1 leaves the same name under env 2 intact.
    assert_eq!(
        cluster
            .aliases
            .remove_alias(tenant_id, 1, mesh_id, "shared-mesh-name"),
        Some(job_a)
    );
    let (rm_wire, rm_msg) =
        query_dns_aaaa_wire(&sw, &warden_a, ip_a, 17, "shared-mesh-name.rvisor.internal");
    assert_same_negative_dns_reply(
        "shared-mesh-name.rvisor.internal",
        &rm_wire,
        &rm_msg,
        unknown_name,
        &unk_a_wire,
        &unk_a_msg,
    );
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw,
            &warden_b,
            ip_b,
            18,
            "shared-mesh-name.rvisor.internal"
        )),
        ip_b
    );

    // Direct same-home-network forwarding does not check environment_id (unchanged).
    send_udp_v6(&warden_c, ip_c, ip_d, b"same-home-ignores-env");
    let mut got_d = None;
    poll_until("same-home C->D delivery across envs", &[&sw], || {
        got_d = recv_one(&warden_d);
        got_d.is_some()
    });
    assert!(got_d.unwrap().payload.ends_with(b"same-home-ignores-env"));
    assert_eq!(sw.stats().mesh_forwarded_frames, 0);
    assert_eq!(sw.stats().cross_tenant_drops, 0);
}

#[test]
fn move_cutover_carries_environment_id_across_stragglers_and_move_in() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);
    let sw3 = cluster.spawn_switch(3, 1);

    let tenant_id = 1u64;
    let mesh = MeshSet::new(&[MESH_ID_BIT | 0x6003]).unwrap();

    let job_moving = JobId::new(9, 1);
    let job_same_sw1 = JobId::new(9, 2);
    let job_diff_sw1 = JobId::new(9, 3);
    let job_same_sw2 = JobId::new(9, 4);
    let job_diff_sw2 = JobId::new(9, 5);
    let job_remote_sw3 = JobId::new(9, 6);

    let (ip_moving, warden_moving1) =
        cluster.register_in_env(&sw1, job_moving, tenant_id, 7, 10, mesh);
    let (ip_same_sw1, warden_same_sw1) =
        cluster.register_in_env(&sw1, job_same_sw1, tenant_id, 7, 20, mesh);
    let (ip_diff_sw1, warden_diff_sw1) =
        cluster.register_in_env(&sw1, job_diff_sw1, tenant_id, 8, 30, mesh);
    let (ip_same_sw2, warden_same_sw2) =
        cluster.register_in_env(&sw2, job_same_sw2, tenant_id, 7, 40, mesh);
    let (ip_diff_sw2, warden_diff_sw2) =
        cluster.register_in_env(&sw2, job_diff_sw2, tenant_id, 8, 50, mesh);
    let (ip_remote_sw3, warden_remote_sw3) =
        cluster.register_in_env(&sw3, job_remote_sw3, tenant_id, 7, 60, mesh);

    // Warm up sw3's location cache so it holds job_moving pointing to sw1 with environment_id = 7.
    send_udp_v6(&warden_remote_sw3, ip_remote_sw3, ip_moving, b"warmup-env7");
    let mut warmup = None;
    poll_until("warmup env 7 frame on sw1", &[&sw3, &sw1], || {
        warmup = recv_one(&warden_moving1);
        warmup.is_some()
    });
    assert!(warmup.unwrap().payload.ends_with(b"warmup-env7"));
    let sw3_cached_before = sw3
        .cached_location(job_moving)
        .expect("sw3 cached job_moving");
    assert_eq!(sw3_cached_before.worker_id, sw1.worker_id());
    assert_eq!(sw3_cached_before.environment_id, 7);

    // Prepare move-in on sw2 carrying environment_id = 7 and mesh, then begin move-out on sw1.
    sw2.prepare_move_in(
        job_moving,
        PlacementEpoch(2),
        10,
        7,
        mesh,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in");
    let move_out = sw1
        .begin_move_out(
            job_moving,
            0,
            sw2.worker_id(),
            sw2.local_tunnel_addr(),
            sw2.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin_move_out");

    // sw1's updated location cache carries environment_id = 7.
    assert_eq!(sw1.cached_location(job_moving).unwrap().environment_id, 7);

    // Moving-out source branch on sw1:
    // - same-env peer forwards straggler and sw2 buffers it;
    // - different-env peer is dropped at sw1 and never forwarded.
    send_udp_v6(&warden_same_sw1, ip_same_sw1, ip_moving, b"straggler-env7");
    poll_until("same-env straggler buffered on sw2", &[&sw1, &sw2], || {
        sw2.stats().move_in_buffered_frames == 1
    });
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);

    send_udp_v6(&warden_diff_sw1, ip_diff_sw1, ip_moving, b"straggler-env8");
    poll_until("diff-env straggler dropped on sw1", &[&sw1, &sw2], || {
        sw1.stats().cross_tenant_drops == 1
    });
    sw2.poll_once();
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 1);
    assert_eq!(sw2.stats().move_in_buffered_frames, 1);

    // Attach moved sandbox on sw2 WITHOUT calling set_mesh_memberships again:
    // environment_id = 7 must come from PendingMoveIn.
    let (port_moving2, warden_moving2) = InMemoryNicPort::pair(256);
    let summary = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: job_moving,
            tenant_id,
            network_id: 10,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port_moving2),
            imported_state: Some(rvisor_worker_switch::ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox");
    assert_eq!(summary.delivered_buffered_frames, 1);
    assert_eq!(sw2.environment_id(job_moving), Some(7));
    assert_eq!(sw2.mesh_memberships(job_moving), Some(mesh));
    assert!(
        recv_one(&warden_moving2)
            .expect("buffered straggler delivered on attach")
            .payload
            .ends_with(b"straggler-env7")
    );

    // Post-attach on sw2: same-env peer delivers; diff-env peer is dropped in both directions.
    send_udp_v6(
        &warden_moving2,
        ip_moving,
        ip_same_sw2,
        b"post-move-env7-ok",
    );
    let mut got_same = None;
    poll_until("post-move same-env delivery on sw2", &[&sw2], || {
        got_same = recv_one(&warden_same_sw2);
        got_same.is_some()
    });
    assert!(got_same.unwrap().payload.ends_with(b"post-move-env7-ok"));
    assert_eq!(sw2.stats().cross_tenant_drops, 0);

    send_udp_v6(
        &warden_moving2,
        ip_moving,
        ip_diff_sw2,
        b"post-move-env7-to-env8",
    );
    poll_until("post-move moving->diff_env drop on sw2", &[&sw2], || {
        sw2.stats().cross_tenant_drops == 1
    });
    assert!(recv_one(&warden_diff_sw2).is_none());

    send_udp_v6(
        &warden_diff_sw2,
        ip_diff_sw2,
        ip_moving,
        b"post-move-env8-to-env7",
    );
    poll_until("post-move diff_env->moving drop on sw2", &[&sw2], || {
        sw2.stats().cross_tenant_drops == 2
    });
    assert!(recv_one(&warden_moving2).is_none());

    // Post-attach DNS on sw2: resolves same-env peer, hides diff-env peer with byte parity.
    let same_sw2_name = format_sandbox_internal_name(job_same_sw2);
    let diff_sw2_name = format_sandbox_internal_name(job_diff_sw2);
    assert_eq!(
        parse_single_aaaa_answer(&query_dns_aaaa(
            &sw2,
            &warden_moving2,
            ip_moving,
            1,
            &same_sw2_name
        )),
        ip_same_sw2
    );
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) =
        query_dns_aaaa_wire(&sw2, &warden_moving2, ip_moving, 2, unknown_name);
    let (diff_wire, diff_msg) =
        query_dns_aaaa_wire(&sw2, &warden_moving2, ip_moving, 3, &diff_sw2_name);
    assert_same_negative_dns_reply(
        &diff_sw2_name,
        &diff_wire,
        &diff_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );

    // Remote straggler from sw3 triggers a `Moved` control frame from sw1 -> sw3;
    // sw3's cached LocationEntry advances to sw2 (epoch 2) and preserves environment_id = 7.
    send_udp_v6(
        &warden_remote_sw3,
        ip_remote_sw3,
        ip_moving,
        b"remote-straggler-after-move",
    );
    let mut got_remote = None;
    poll_until(
        "remote straggler delivered and Moved received on sw3",
        &[&sw3, &sw1, &sw2],
        || {
            if got_remote.is_none() {
                got_remote = recv_one(&warden_moving2);
            }
            got_remote.is_some() && sw3.stats().moved_control_received == 1
        },
    );
    assert!(
        got_remote
            .unwrap()
            .payload
            .ends_with(b"remote-straggler-after-move")
    );
    let sw3_cached_after = sw3
        .cached_location(job_moving)
        .expect("sw3 cached location after Moved");
    assert_eq!(sw3_cached_after.worker_id, sw2.worker_id());
    assert_eq!(sw3_cached_after.epoch, PlacementEpoch(2));
    assert_eq!(sw3_cached_after.environment_id, 7);
}
