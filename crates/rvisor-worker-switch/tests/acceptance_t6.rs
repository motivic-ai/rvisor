#![forbid(unsafe_code)]

//! End-to-end acceptance tests and built-in benchmarks for packages T5
//! (Virtual NIC Ring Protocol), T6 (`rvisor-worker-switch`), and L4 (Move Cutover).

#[path = "support/temp_dir.rs"]
mod temp_dir;

use temp_dir::TempDirGuard;

use std::collections::HashSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::process::{Child, Command, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    AEAD_ENVELOPE_PREFIX_LEN, CaptureEgressSink, CidrRule, DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA,
    DNS_TYPE_HTTPS, DNS_TYPE_SVCB, DedicatedIngressIp, DnsMessage, DnsRecord,
    EDNS0_UDP_PAYLOAD_SIZE, EgressBlock, EgressPolicy, ExportedVerdict, FlowKey,
    ImportedSandboxState, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    IpCidr, LocationEntry, ManualClock, MeshSet, MockUpstreamResolver, NIC_PROTOCOL_VERSION,
    NicFrame, NicFrameFlags, NicHello, NicPort, NonceGenerator, RCODE_NOERROR, RCODE_NXDOMAIN,
    RCODE_REFUSED, RateLimits, SandboxRegistration, StateTokenError, Switch, SwitchConfig,
    SwitchError, TransportMeta, TunnelCrypto, TunnelFlags, TunnelHeader, UdpTunnelTransport,
    UnixNicConnection, UnixNicListener, VirtNicFrameHeader, WardenNicHandle, aead_open, aead_seal,
    build_dns_query, build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_tcp_packet,
    build_ipv6_udp_packet, build_svcb_rdata, build_tls_client_hello, chacha20_block,
    chacha20_xor_in_place, encode_tunnel_datagram, format_sandbox_internal_name, hmac_sha256,
    parse_ip_packet, parse_ip_packet_with_gso, poly1305_mac, run_cli, segment_tcp_gso, sha256,
    svcb_rdata_has_ech, tcp_flags, verify_ipv4_header_checksum, verify_tcp_checksum,
};

fn hex_decode(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    assert_eq!(clean.len() % 2, 0);
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
        .collect()
}

struct TestCluster {
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    inter_region_key: [u8; 32],
    policy_token_key: [u8; 32],
}

impl TestCluster {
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

    fn spawn_switch(
        &self,
        worker_id: u64,
        region_id: u16,
        intra_region_key: Option<[u8; 32]>,
        egress_sink: Option<Arc<CaptureEgressSink>>,
    ) -> Switch {
        let mut cfg = SwitchConfig::new(
            worker_id,
            region_id,
            self.inter_region_key,
            self.policy_token_key,
        );
        cfg.tunnel_crypto.intra_region_key = intra_region_key;
        self.spawn_switch_with_config(cfg, egress_sink)
    }

    fn spawn_switch_with_config(
        &self,
        cfg: SwitchConfig,
        egress_sink: Option<Arc<CaptureEgressSink>>,
    ) -> Switch {
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        let sink = egress_sink.map(|s| s as Arc<dyn rvisor_worker_switch::EgressSink>);
        Switch::new(
            cfg,
            transport,
            Arc::clone(&self.locations) as Arc<dyn rvisor_worker_switch::LocationLookup>,
            Arc::clone(&self.aliases) as Arc<dyn rvisor_worker_switch::AliasDirectory>,
            Arc::clone(&self.upstream) as Arc<dyn rvisor_worker_switch::UpstreamResolver>,
            Arc::clone(&self.clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
            sink,
        )
        .expect("create switch")
    }

    #[allow(clippy::too_many_arguments)]
    fn register_sandbox(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        epoch: PlacementEpoch,
        lease_deadline_ms: u64,
        egress_blocks: Vec<EgressBlock>,
        dedicated_ingress_ips: Vec<DedicatedIngressIp>,
        egress_policy: EgressPolicy,
        rate_limits: RateLimits,
        imported_state: Option<ImportedSandboxState>,
    ) -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(2048);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch,
                lease_deadline_ms,
                egress_blocks,
                dedicated_ingress_ips,
                egress_policy,
                rate_limits,
                nic: Arc::new(port),
                imported_state,
            })
            .expect("register sandbox");
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch,
            tenant_id,
            environment_id: 0,
            network_id,
            mesh_ids: MeshSet::EMPTY,
        });
        (ipv6, warden)
    }
}

fn pump_switches(switches: &[&Switch], rounds: usize) {
    for _ in 0..rounds {
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if work == 0 {
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

fn build_ipv4_icmp_echo(src: Ipv4Addr, dst: Ipv4Addr, echo_id: u16, seq: u16) -> Vec<u8> {
    let mut pkt = vec![0u8; 28];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
    pkt[8] = 64;
    pkt[9] = rvisor_worker_switch::IPPROTO_ICMP;
    pkt[12..16].copy_from_slice(&src.octets());
    pkt[16..20].copy_from_slice(&dst.octets());
    let ip_csum = rvisor_worker_switch::ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    pkt[20] = 8; // Echo Request
    pkt[21] = 0;
    pkt[24..26].copy_from_slice(&echo_id.to_be_bytes());
    pkt[26..28].copy_from_slice(&seq.to_be_bytes());
    let icmp_csum = rvisor_worker_switch::internet_checksum(&pkt[20..28]);
    pkt[22..24].copy_from_slice(&icmp_csum.to_be_bytes());
    pkt
}

// ============================================================================
// 1. Official RFC 8439 (ChaCha20-Poly1305) & RFC 4231 (HMAC-SHA256) Vectors
// ============================================================================

#[test]
fn t6_crypto_rfc8439_and_rfc4231_official_vectors() {
    // FIPS 180-4 SHA-256
    assert_eq!(
        sha256(b"abc").as_slice(),
        hex_decode("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").as_slice()
    );

    // RFC 8439 Section 2.3.2 ChaCha20 block vector
    let chacha_key: [u8; 32] =
        hex_decode("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
            .try_into()
            .unwrap();
    let chacha_nonce: [u8; 12] = hex_decode("000000090000004a00000000").try_into().unwrap();
    let block = chacha20_block(&chacha_key, 1, &chacha_nonce);
    let expected_block = hex_decode(
        "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e\
         d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e",
    );
    assert_eq!(block.as_slice(), expected_block.as_slice());

    // RFC 8439 Section 2.4.2 ChaCha20 encryption vector
    let enc_nonce: [u8; 12] = hex_decode("000000000000004a00000000").try_into().unwrap();
    let mut pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
    chacha20_xor_in_place(&chacha_key, 1, &enc_nonce, &mut pt);
    let expected_stream_ct = hex_decode(
        "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0b\
         f91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d8\
         07ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736\
         5af90bbf74a35be6b40b8eedf2785e42874d",
    );
    assert_eq!(pt, expected_stream_ct);

    // RFC 8439 Section 2.5.2 Poly1305 vector
    let poly_key: [u8; 32] =
        hex_decode("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")
            .try_into()
            .unwrap();
    assert_eq!(
        poly1305_mac(&poly_key, b"Cryptographic Forum Research Group").as_slice(),
        hex_decode("a8061dc1305136c6c22b8baf0c0127a9").as_slice()
    );

    // RFC 8439 Section 2.8.2 AEAD vector
    let aead_key: [u8; 32] =
        hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
    let aead_nonce: [u8; 12] = hex_decode("070000004041424344454647").try_into().unwrap();
    let aad = hex_decode("50515253c0c1c2c3c4c5c6c7");
    let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let (ct, tag) = aead_seal(&aead_key, &aead_nonce, &aad, plaintext);
    assert_eq!(
        ct,
        hex_decode(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b6116"
        )
    );
    assert_eq!(
        tag.as_slice(),
        hex_decode("1ae10b594f09e26a7e902ecbd0600691").as_slice()
    );
    assert_eq!(
        aead_open(&aead_key, &aead_nonce, &aad, &ct, &tag).unwrap(),
        plaintext
    );

    // RFC 4231 HMAC-SHA256 Test Cases 1, 2, 3, 4, 6, 7
    assert_eq!(
        hmac_sha256(&[0x0bu8; 20], b"Hi There").as_slice(),
        hex_decode("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
    );
    assert_eq!(
        hmac_sha256(b"Jefe", b"what do ya want for nothing?").as_slice(),
        hex_decode("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
    );
    assert_eq!(
        hmac_sha256(&[0xaau8; 20], &[0xddu8; 50]).as_slice(),
        hex_decode("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
    );
    let key4 = hex_decode("0102030405060708090a0b0c0d0e0f10111213141516171819");
    assert_eq!(
        hmac_sha256(&key4, &[0xcdu8; 50]).as_slice(),
        hex_decode("82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b").as_slice()
    );
    assert_eq!(
        hmac_sha256(
            &[0xaau8; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )
        .as_slice(),
        hex_decode("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
    );
    assert_eq!(
        hmac_sha256(
            &[0xaau8; 131],
            b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm."
        )
        .as_slice(),
        hex_decode("9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2").as_slice()
    );
}

// ============================================================================
// 2. T5 Virtual NIC Protocol (N / N-1) & Unix-Socket Transport
// ============================================================================

#[test]
fn t5_virtual_nic_protocol_n_and_n_minus_1_and_unix_transport() {
    let dir = TempDirGuard::new("t5-unix");
    let sock_path = dir.0.join("warden-nic.sock");

    let listener = UnixNicListener::bind(&sock_path).unwrap();
    let client_path = sock_path.clone();

    // Client speaks N-1 (version 1); server speaks [1, 2] -> negotiates version 1.
    let client = std::thread::spawn(move || {
        let mut h = NicHello::local_default();
        h.min_version = 1;
        h.max_version = 1;
        let mut conn = UnixNicConnection::connect_with_hello(&client_path, h).unwrap();
        assert_eq!(conn.negotiated_version(), 1);

        let big_payload = vec![0x7Au8; 65_536];
        let gso = NicFrame::new_gso_tcp(big_payload.clone(), 1460, true);
        conn.send_frame(&gso).unwrap();

        let rx0 = conn.recv_frame().unwrap();
        let rx1 = conn.recv_frame().unwrap();
        assert_eq!(rx0.header.seq, 0);
        assert_eq!(rx1.header.seq, 1);
        // Publish consumer_idx = 1 (frame 0 consumed, frame 1 still unconsumed!)
        conn.send_consumer_idx_update(1).unwrap();
        (rx0.payload, rx1.payload)
    });

    let server_conn = listener.accept().unwrap();
    assert_eq!(server_conn.negotiated_version(), 1);
    let port = server_conn.into_nic_port(64).unwrap();

    // Receive the 64 KiB GSO frame over Unix socket
    let mut tx = Vec::new();
    for _ in 0..100 {
        if port.tx_dequeue_batch(&mut tx, 8) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].header.version, 1);
    assert_eq!(tx[0].header.gso_mss, 1460);
    assert_eq!(tx[0].payload.len(), 65_536);

    // Send 2 RX frames
    port.rx_enqueue_batch(&[
        NicFrame::new_ip(b"pkt0".to_vec()),
        NicFrame::new_ip(b"pkt1".to_vec()),
    ]);
    let (p0, p1) = client.join().unwrap();
    assert_eq!(p0, b"pkt0");
    assert_eq!(p1, b"pkt1");

    for _ in 0..100 {
        if port.rx_consumer_idx() == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(port.rx_consumer_idx(), 1);
    // Drain from published consumer_idx = 1 -> yields ONLY pkt1 (zero double delivery of pkt0!)
    let drained = port.drain_rx_from(1);
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].payload, b"pkt1");

    // Current N version header check
    let hdr = VirtNicFrameHeader::new(NicFrameFlags::DEDICATED_INGRESS, 128, 0);
    assert_eq!(hdr.version, NIC_PROTOCOL_VERSION);
    let raw = hdr.encode().unwrap();
    assert_eq!(VirtNicFrameHeader::decode(&raw).unwrap(), hdr);
}

// ============================================================================
// 3. Same-Worker 64 KiB GSO Fast Path + Cross-Worker UDP Tunnel GSO/GRO
// ============================================================================

#[test]
fn t6_local_gso_preservation_and_cross_worker_udp_gso_gro_tunnel() {
    let cluster = TestCluster::new();
    let sw1 = cluster.spawn_switch(1, 1, None, None);
    let sw2 = cluster.spawn_switch(2, 1, None, None);

    let id_a = JobId::new(1, 100);
    let id_b = JobId::new(1, 101); // same worker as A
    let id_c = JobId::new(1, 200); // remote worker (sw2)

    let (ip_a, warden_a) = cluster.register_sandbox(
        &sw1,
        id_a,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_b, warden_b) = cluster.register_sandbox(
        &sw1,
        id_b,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_c, warden_c) = cluster.register_sandbox(
        &sw2,
        id_c,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );

    // --- Part A: Same-worker fast path preserves 64 KiB GSO frame WITHOUT segmenting ---
    let payload_64k: Vec<u8> = (0..65_536usize).map(|i| ((i * 31) % 253) as u8).collect();
    let local_pkt = build_ipv6_tcp_packet(
        ip_a,
        ip_b,
        41000,
        8080,
        1000,
        2000,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &payload_64k,
    );
    warden_a
        .tx_send(NicFrame::new_gso_tcp(local_pkt.clone(), 1460, true))
        .unwrap();
    sw1.poll_once();

    let mut rx_b = Vec::new();
    warden_b.rx_recv_batch(&mut rx_b, 16);
    assert_eq!(rx_b.len(), 1, "local GSO frame must NOT be segmented");
    assert!(rx_b[0].header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert_eq!(rx_b[0].header.gso_mss, 1460);
    assert_eq!(rx_b[0].payload, local_pkt);
    assert_eq!(sw1.stats().local_forwarded_frames, 1);
    assert_eq!(sw1.stats().gso_segments_emitted, 0);

    // --- Part B: Verify 64 KiB -> 1460B MSS GSO segmentation headers & checksums ---
    let remote_pkt_64k = build_ipv6_tcp_packet(
        ip_a,
        ip_c,
        42000,
        9000,
        50_000,
        60_000,
        tcp_flags::ACK | tcp_flags::PSH | tcp_flags::CWR | tcp_flags::FIN,
        65535,
        &payload_64k,
    );
    let gso_frame_64k = NicFrame::new_gso_tcp(remote_pkt_64k, 1460, true);
    let segs = segment_tcp_gso(&gso_frame_64k);
    assert_eq!(segs.len(), 45); // 44 * 1460 + 1296 = 65536
    let mut seq_cursor = 50_000u32;
    for (idx, seg) in segs.iter().enumerate() {
        assert!(
            verify_tcp_checksum(seg),
            "invalid TCP checksum on seg {idx}"
        );
        let parsed = parse_ip_packet(seg).unwrap();
        let TransportMeta::Tcp {
            seq,
            flags,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP");
        };
        assert_eq!(seq, seq_cursor);
        seq_cursor = seq_cursor.wrapping_add(payload_len as u32);
        assert_eq!(flags & tcp_flags::CWR != 0, idx == 0);
        assert_eq!(flags & tcp_flags::PSH != 0, idx + 1 == segs.len());
        assert_eq!(flags & tcp_flags::FIN != 0, idx + 1 == segs.len());
    }

    // Also verify IPv4 GSO 64 KiB -> 1460B MSS IPv4 header + TCP checksums
    let v4_64k = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(203, 0, 113, 1),
        45000,
        443,
        1_000,
        2_000,
        tcp_flags::ACK | tcp_flags::PSH | tcp_flags::CWR,
        65535,
        &payload_64k,
    );
    let v4_segs = segment_tcp_gso(&NicFrame::new_gso_tcp(v4_64k, 1460, false));
    assert_eq!(v4_segs.len(), 45);
    for seg in &v4_segs {
        assert!(verify_ipv4_header_checksum(seg));
        assert!(verify_tcp_checksum(seg));
    }

    // --- Part C: Real cross-worker UDP tunnel GSO -> UDP 127.0.0.1:0 -> GRO coalescing ---
    warden_a.tx_send(gso_frame_64k).unwrap();
    pump_switches(&[&sw1, &sw2], 20);

    assert_eq!(sw1.stats().gso_segments_emitted, 45);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 45);
    assert_eq!(sw2.stats().tunnel_rx_datagrams, 45);

    let mut rx_c = Vec::new();
    warden_c.rx_recv_batch(&mut rx_c, 64);
    // 45 segments of 1460B coalesce via GRO into <= 2 frames (44*1460 + 20 = 64260 <= 65535, plus tail 1296B)!
    assert!(
        rx_c.len() <= 2 && !rx_c.is_empty(),
        "expected GRO coalescing into 1-2 frames, got {}",
        rx_c.len()
    );
    assert!(
        rx_c[0].header.flags.contains(NicFrameFlags::GRO_COALESCED),
        "first RX frame must be GRO coalesced"
    );

    let mut reassembled_c = Vec::new();
    for frame in &rx_c {
        assert!(verify_tcp_checksum(&frame.payload));
        let parsed = parse_ip_packet(&frame.payload).unwrap();
        let TransportMeta::Tcp {
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP");
        };
        reassembled_c
            .extend_from_slice(&frame.payload[payload_offset..payload_offset + payload_len]);
    }
    assert_eq!(reassembled_c, payload_64k);
}

// ============================================================================
// 4. Inter-Region Encrypted/Authenticated Tunnel + Tamper Rejection
// ============================================================================

#[test]
fn t6_inter_region_encrypted_tunnel_and_tamper_rejection() {
    let cluster = TestCluster::new();
    let intra_key = [0x77u8; 32];
    let sw_us_east = cluster.spawn_switch(1, 1, Some(intra_key), None);
    let sw_eu_west = cluster.spawn_switch(2, 2, Some(intra_key), None);

    let id_a = JobId::new(1, 1);
    let id_b = JobId::new(1, 2);
    let (ip_a, warden_a) = cluster.register_sandbox(
        &sw_us_east,
        id_a,
        1,
        42,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_b, warden_b) = cluster.register_sandbox(
        &sw_eu_west,
        id_b,
        1,
        42,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );

    // Genuine inter-region packet -> encrypted with ChaCha20-Poly1305 & delivered!
    let msg = build_ipv6_udp_packet(ip_a, ip_b, 5000, 6000, b"cross-region-encrypted-payload");
    warden_a.tx_send(NicFrame::new_ip(msg.clone())).unwrap();
    pump_switches(&[&sw_us_east, &sw_eu_west], 10);

    let mut rx_b = Vec::new();
    warden_b.rx_recv_batch(&mut rx_b, 8);
    assert_eq!(rx_b.len(), 1);
    assert_eq!(rx_b[0].payload, msg);

    // Raw UDP attacker injecting tampered / unencrypted inter-region datagrams into sw_eu_west
    let attacker = UdpSocket::bind("127.0.0.1:0").unwrap();
    let crypto = TunnelCrypto {
        inter_region_key: cluster.inter_region_key,
        inter_region_key_id: 0,
        intra_region_key: Some(intra_key),
    };
    let nonce_gen = NonceGenerator::new();

    // (a) Unencrypted inter-region datagram (src_region=1 -> dst_region=2 without ENCRYPTED flag)
    let raw_unenc_hdr = TunnelHeader::data(
        id_b,
        42,
        PlacementEpoch(1),
        1,
        2,
        TunnelFlags::NONE,
        msg.len() as u32,
    );
    let mut unenc_wire = raw_unenc_hdr.encode().unwrap().to_vec();
    unenc_wire.extend_from_slice(&msg);
    attacker
        .send_to(&unenc_wire, sw_eu_west.local_tunnel_addr())
        .unwrap();

    // (b) Ciphertext-tampered encrypted inter-region datagram
    let valid_enc = encode_tunnel_datagram(raw_unenc_hdr, &msg, &crypto, &nonce_gen).unwrap();
    let mut bad_ct = valid_enc.clone();
    bad_ct[TunnelHeader::WIRE_LEN + AEAD_ENVELOPE_PREFIX_LEN + 2] ^= 0xff;
    attacker
        .send_to(&bad_ct, sw_eu_west.local_tunnel_addr())
        .unwrap();

    // (c) AAD-tampered (flipped network_id bit at offset 24 in header)
    let mut bad_aad = valid_enc;
    bad_aad[24] ^= 0x01;
    attacker
        .send_to(&bad_aad, sw_eu_west.local_tunnel_addr())
        .unwrap();

    // (d) Unauthenticated intra-region datagram when intra_region_key is required
    let intra_unauth_hdr = TunnelHeader::data(
        id_b,
        42,
        PlacementEpoch(1),
        2,
        2,
        TunnelFlags::NONE,
        msg.len() as u32,
    );
    let mut intra_unauth = intra_unauth_hdr.encode().unwrap().to_vec();
    intra_unauth.extend_from_slice(&msg);
    attacker
        .send_to(&intra_unauth, sw_eu_west.local_tunnel_addr())
        .unwrap();

    pump_switches(&[&sw_eu_west], 10);

    // Zero forged packets delivered; all 4 rejected by crypto auth!
    let mut rx_after = Vec::new();
    warden_b.rx_recv_batch(&mut rx_after, 8);
    assert!(rx_after.is_empty());
    assert_eq!(sw_eu_west.stats().crypto_auth_drops, 4);
}

// ============================================================================
// 5. M6 Demo 5: Register 10,000 Sandboxes with Zero Host Netns / Veth
// ============================================================================

#[test]
fn t6_demo5_register_10000_sandboxes_zero_host_netns() {
    let cluster = TestCluster::new();
    let sw = cluster.spawn_switch(1, 1, None, None);

    const N: u64 = 10_000;
    let mut ports = Vec::with_capacity(N as usize);
    for _ in 0..N {
        let (port, _warden) = InMemoryNicPort::pair(8);
        ports.push(Arc::new(port) as Arc<dyn NicPort>);
    }

    let mut seen_ips = HashSet::with_capacity(N as usize);
    let start = Instant::now();
    for (i, nic) in ports.into_iter().enumerate() {
        let job_id = JobId::new((i % 64) as u16, (i as u64) + 1);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: (i % 100) as u64,
                network_id: (i % 100) as u64,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 60_000,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic,
                imported_state: None,
            })
            .unwrap();
        seen_ips.insert(ipv6);
    }
    let elapsed = start.elapsed();
    let us_per_sandbox = elapsed.as_secs_f64() * 1_000_000.0 / (N as f64);

    assert_eq!(sw.registered_sandbox_count(), N as usize);
    assert_eq!(seen_ips.len(), N as usize);
    println!(
        "[Demo 5] registered {N} sandboxes (0 host netns/veth) in {:.2} ms ({us_per_sandbox:.2} us/sandbox)",
        elapsed.as_secs_f64() * 1000.0
    );

    // Clean teardown
    for i in 0..N {
        let job_id = JobId::new((i % 64) as u16, i + 1);
        assert!(sw.unregister_sandbox(job_id).is_some());
    }
    assert_eq!(sw.registered_sandbox_count(), 0);
}

// ============================================================================
// 6. M6 Demo 6: Egress Policy, Metadata Block, DNS ECH Strip, Split 2 KiB PQ
//    ClientHello, Spoofed Source Block, Forged Token Reject, Switch Restart
// ============================================================================

#[test]
fn t6_demo6_egress_policy_dns_ech_split_pq_sni_spoof_and_restart() {
    let cluster = TestCluster::new();
    let egress_sink = Arc::new(CaptureEgressSink::new());
    let sw = cluster.spawn_switch(1, 1, None, Some(Arc::clone(&egress_sink)));
    let addr_cfg = sw.address_config().clone();

    let pub_ip = Ipv4Addr::new(198, 51, 100, 42);
    let egress_block = EgressBlock {
        region_id: 1,
        public_ipv4: pub_ip,
        port_base: 10_000,
        port_len: 64,
    };
    let dedicated_ip = Ipv4Addr::new(203, 0, 113, 99);
    let allowed_dst = Ipv4Addr::new(93, 184, 216, 34);
    let metadata_v4 = Ipv4Addr::new(169, 254, 169, 254);
    let metadata_v6 = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

    // Seed upstream DNS records (including HTTPS type 65 & SVCB type 64 carrying ECH key=5,
    // plus a DNS rebinding attempt pointing to AWS metadata 169.254.169.254!)
    cluster.upstream.add_a("api.example.com", allowed_dst, 300);
    cluster
        .upstream
        .add_a("rebind.example.com", metadata_v4, 300);
    let https_with_ech = build_svcb_rdata(
        1,
        ".",
        &[
            (1, b"\x02h2"),
            (4, &allowed_dst.octets()),
            (5, b"encrypted-client-hello-config-must-be-stripped"),
        ],
    );
    assert!(svcb_rdata_has_ech(&https_with_ech));
    cluster.upstream.add_record(
        "api.example.com",
        DNS_TYPE_HTTPS,
        DnsRecord {
            name: "api.example.com".into(),
            rtype: DNS_TYPE_HTTPS,
            rclass: DNS_CLASS_IN,
            ttl: 300,
            rdata: https_with_ech.clone(),
        },
    );
    cluster.upstream.add_record(
        "api.example.com",
        DNS_TYPE_SVCB,
        DnsRecord {
            name: "api.example.com".into(),
            rtype: DNS_TYPE_SVCB,
            rclass: DNS_CLASS_IN,
            ttl: 300,
            rdata: https_with_ech,
        },
    );

    // --- Part A: Deny-all sandbox blocks EVERYTHING external (including metadata & external DNS) ---
    let deny_id = JobId::new(1, 1);
    let (deny_ipv6, deny_warden) = cluster.register_sandbox(
        &sw,
        deny_id,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![egress_block],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let peer_id = JobId::new(1, 2);
    let (peer_ipv6, _) = cluster.register_sandbox(
        &sw,
        peer_id,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    cluster.aliases.set_alias(1, 0, 10, "backend", peer_id);

    // Deny-all blocks external TCP, metadata IPv4, and external DNS
    deny_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            10_001,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    deny_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            metadata_v4,
            10_002,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    let ext_dns_q = build_dns_query(1, "api.example.com", DNS_TYPE_A);
    deny_warden
        .tx_send(NicFrame::new_ip(build_ipv4_udp_packet(
            addr_cfg.sandbox_local_ipv4,
            addr_cfg.dns_ipv4,
            51000,
            53,
            &ext_dns_q,
        )))
        .unwrap();
    // Internal `.rvisor.internal` resolution STILL works in deny-all sandbox!
    let int_alias_q = build_dns_query(2, "backend.rvisor.internal", DNS_TYPE_AAAA);
    deny_warden
        .tx_send(NicFrame::new_ip(build_ipv6_udp_packet(
            deny_ipv6,
            addr_cfg.dns_ipv6,
            51001,
            53,
            &int_alias_q,
        )))
        .unwrap();
    let int_id_q = build_dns_query(3, &format_sandbox_internal_name(peer_id), DNS_TYPE_AAAA);
    deny_warden
        .tx_send(NicFrame::new_ip(build_ipv6_udp_packet(
            deny_ipv6,
            addr_cfg.dns_ipv6,
            51002,
            53,
            &int_id_q,
        )))
        .unwrap();
    sw.poll_once();
    assert!(
        egress_sink.is_empty(),
        "deny-all must emit zero egress packets"
    );

    let mut deny_rx = Vec::new();
    deny_warden.rx_recv_batch(&mut deny_rx, 16);
    assert_eq!(deny_rx.len(), 3);
    // Parse the 3 DNS responses
    for frame in &deny_rx {
        let p = parse_ip_packet(&frame.payload).unwrap();
        let TransportMeta::Udp {
            payload_offset,
            payload_len,
            ..
        } = p.transport
        else {
            panic!("expected UDP DNS reply");
        };
        let dns = DnsMessage::parse(&frame.payload[payload_offset..payload_offset + payload_len])
            .unwrap();
        match dns.id {
            1 => assert_eq!(dns.rcode(), RCODE_REFUSED),
            2 | 3 => {
                assert_eq!(dns.rcode(), RCODE_NOERROR);
                assert_eq!(dns.answers.len(), 1);
                assert_eq!(dns.answers[0].rdata, peer_ipv6.octets());
            }
            other => panic!("unexpected DNS id {other}"),
        }
    }

    // --- Part B: Broad CIDR 0.0.0.0/0 STILL blocks cloud metadata 169.254.169.254 & fd00:ec2::254 ---
    let broad_id = JobId::new(1, 3);
    let mut broad_policy = EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
        IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0),
    ]);
    broad_policy.cidr_rules.push(CidrRule::allow(IpCidr::v4(
        Ipv4Addr::new(93, 184, 216, 0),
        24,
    )));
    let (_, broad_warden) = cluster.register_sandbox(
        &sw,
        broad_id,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![egress_block],
        vec![DedicatedIngressIp {
            region_id: 2,
            ip: IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
        }],
        broad_policy,
        RateLimits::UNLIMITED,
        None,
    );
    broad_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            metadata_v4,
            10_010,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    broad_warden
        .tx_send(NicFrame::new_ip(build_ipv6_tcp_packet(
            Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
            metadata_v6,
            10_011,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    assert!(
        egress_sink.is_empty(),
        "cloud metadata IPv4 & IPv6 must remain blocked under broad 0.0.0.0/0 / ::/0"
    );

    // --- Part C: Domain-allowlist sandbox ---
    let dom_id = JobId::new(1, 10);
    let dom_policy = EgressPolicy::allow_domains(["*.example.com"]);
    let (_, dom_warden) = cluster.register_sandbox(
        &sw,
        dom_id,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![egress_block],
        vec![DedicatedIngressIp {
            region_id: 3,
            ip: IpAddr::V4(dedicated_ip),
        }],
        dom_policy.clone(),
        RateLimits::UNLIMITED,
        None,
    );

    // C1. DNS proxy: query A (UDP/53), HTTPS (UDP/53), SVCB (TCP/53), and DNS rebinding to metadata!
    for (id, qname, qtype) in [
        (10, "api.example.com", DNS_TYPE_A),
        (11, "api.example.com", DNS_TYPE_HTTPS),
        (12, "rebind.example.com", DNS_TYPE_A),
        (13, "blocked.evil.org", DNS_TYPE_A),
    ] {
        let q = build_dns_query(id, qname, qtype);
        dom_warden
            .tx_send(NicFrame::new_ip(build_ipv4_udp_packet(
                addr_cfg.sandbox_local_ipv4,
                addr_cfg.dns_ipv4,
                52000 + id,
                53,
                &q,
            )))
            .unwrap();
    }
    sw.poll_once();

    let mut dns_replies = Vec::new();
    dom_warden.rx_recv_batch(&mut dns_replies, 16);
    assert_eq!(dns_replies.len(), 4);
    for frame in &dns_replies {
        let p = parse_ip_packet(&frame.payload).unwrap();
        let TransportMeta::Udp {
            payload_offset,
            payload_len,
            ..
        } = p.transport
        else {
            panic!("expected UDP DNS");
        };
        let msg = DnsMessage::parse(&frame.payload[payload_offset..payload_offset + payload_len])
            .unwrap();
        match msg.id {
            10 => {
                assert_eq!(msg.rcode(), RCODE_NOERROR);
                assert_eq!(msg.answers[0].rdata, allowed_dst.octets());
                // Also verify additional HTTPS/SVCB records had ECH stripped!
                for rr in &msg.additional {
                    if rr.rtype == DNS_TYPE_HTTPS || rr.rtype == DNS_TYPE_SVCB {
                        assert!(!svcb_rdata_has_ech(&rr.rdata));
                    }
                }
            }
            11 => {
                assert_eq!(msg.rcode(), RCODE_NOERROR);
                assert_eq!(msg.answers.len(), 1);
                assert!(
                    !svcb_rdata_has_ech(&msg.answers[0].rdata),
                    "ECH SvcParam (key=5) MUST be stripped from HTTPS RR!"
                );
            }
            12 => assert_eq!(msg.rcode(), RCODE_NOERROR),
            13 => assert_eq!(msg.rcode(), RCODE_REFUSED),
            other => panic!("unexpected id {other}"),
        }
    }
    assert!(
        cluster
            .upstream
            .observed_edns_sizes()
            .iter()
            .all(|&sz| sz == EDNS0_UDP_PAYLOAD_SIZE),
        "all upstream queries must advertise EDNS0 1232"
    );

    // C2. Verify TCP/53 DNS proxy also strips ECH from SVCB (type 64)!
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            addr_cfg.sandbox_local_ipv4,
            addr_cfg.dns_ipv4,
            53000,
            53,
            100,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    let mut tcp_dns_rx = Vec::new();
    dom_warden.rx_recv_batch(&mut tcp_dns_rx, 8);
    assert_eq!(tcp_dns_rx.len(), 1);
    let syn_ack = parse_ip_packet(&tcp_dns_rx[0].payload).unwrap();
    let TransportMeta::Tcp { seq: srv_seq, .. } = syn_ack.transport else {
        panic!("expected TCP SYN-ACK");
    };
    let svcb_q = build_dns_query(14, "api.example.com", DNS_TYPE_SVCB);
    let mut tcp_dns_payload = (svcb_q.len() as u16).to_be_bytes().to_vec();
    tcp_dns_payload.extend_from_slice(&svcb_q);
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            addr_cfg.sandbox_local_ipv4,
            addr_cfg.dns_ipv4,
            53000,
            53,
            101,
            srv_seq + 1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &tcp_dns_payload,
        )))
        .unwrap();
    sw.poll_once();
    tcp_dns_rx.clear();
    dom_warden.rx_recv_batch(&mut tcp_dns_rx, 8);
    assert_eq!(tcp_dns_rx.len(), 1);
    let tcp_resp = parse_ip_packet(&tcp_dns_rx[0].payload).unwrap();
    let TransportMeta::Tcp {
        payload_offset,
        payload_len,
        ..
    } = tcp_resp.transport
    else {
        panic!("expected TCP DNS response");
    };
    let framed = &tcp_dns_rx[0].payload[payload_offset..payload_offset + payload_len];
    let wire_len = u16::from_be_bytes([framed[0], framed[1]]) as usize;
    let svcb_msg = DnsMessage::parse(&framed[2..2 + wire_len]).unwrap();
    assert_eq!(svcb_msg.answers.len(), 1);
    assert!(!svcb_rdata_has_ech(&svcb_msg.answers[0].rdata));

    // C3. DNS rebinding to metadata 169.254.169.254 MUST still be blocked!
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            metadata_v4,
            10_005,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    assert!(egress_sink.is_empty());

    // C4. UDP / QUIC to learned IP MUST be denied under domain-only policy!
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_udp_packet(
            pub_ip,
            allowed_dst,
            10_006,
            443,
            b"quic-initial-packet",
        )))
        .unwrap();
    sw.poll_once();
    assert!(egress_sink.is_empty());

    // C5. Compromised warden spoofing source IP / port / ICMP ID outside egress block MUST be dropped!
    let spoof_before = sw.stats().spoofed_egress_drops;
    // Wrong port (outside 10000..10064)
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            10_064,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    // Wrong public IP (another tenant's IP!)
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 99),
            allowed_dst,
            10_001,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    // Spoofed ICMP echo ID outside block
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_icmp_echo(
            pub_ip,
            allowed_dst,
            20_000,
            1,
        )))
        .unwrap();
    sw.poll_once();
    assert_eq!(sw.stats().spoofed_egress_drops, spoof_before + 3);
    assert!(egress_sink.is_empty());

    // C6. 2,048+ byte Post-Quantum TLS ClientHello (`api.example.com`) split across
    //     1-byte AND out-of-order TCP segments -> ALLOWED & released in exact order!
    let pq_hello = build_tls_client_hello("api.example.com", 2048);
    assert!(pq_hello.len() > 2048);
    let flow_sport = 10_010u16;
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            flow_sport,
            443,
            5000,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    let syn_out = egress_sink.take_all();
    assert_eq!(syn_out.len(), 1);
    assert_eq!(syn_out[0].target_region_id, 1);

    // Send first 32 bytes as 1-byte segments in REVERSE order (excluding byte 0),
    // then remaining bytes in out-of-order 100-byte chunks, then byte 0 LAST!
    let mut seq_chunks: Vec<(usize, usize)> = Vec::new();
    for i in (1..32).rev() {
        seq_chunks.push((i, i + 1));
    }
    let mut off = 32usize;
    let mut tail_chunks = Vec::new();
    while off < pq_hello.len() {
        let end = (off + 100).min(pq_hello.len());
        tail_chunks.push((off, end));
        off = end;
    }
    // Reverse tail chunks for out-of-order delivery
    tail_chunks.reverse();
    seq_chunks.extend(tail_chunks);

    for (start_off, end_off) in &seq_chunks {
        let seg = build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            flow_sport,
            443,
            5001 + *start_off as u32,
            1,
            tcp_flags::ACK,
            65535,
            &pq_hello[*start_off..*end_off],
        );
        dom_warden.tx_send(NicFrame::new_ip(seg)).unwrap();
        sw.poll_once();
        assert!(
            egress_sink.is_empty(),
            "switch must hold segments until SNI is verified"
        );
    }

    // Now send byte 0 -> completes contiguous stream -> SNI matches -> ALL segments released!
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            flow_sport,
            443,
            5001,
            1,
            tcp_flags::ACK,
            65535,
            &pq_hello[0..1],
        )))
        .unwrap();
    sw.poll_once();
    let released = egress_sink.take_all();
    assert_eq!(released.len(), seq_chunks.len() + 1);
    // Verify reassembled released bytes equal original ClientHello in exact sequence order
    let mut released_bytes = Vec::new();
    for ep in &released {
        let p = parse_ip_packet(&ep.payload).unwrap();
        let TransportMeta::Tcp {
            payload_offset,
            payload_len,
            ..
        } = p.transport
        else {
            panic!("expected TCP");
        };
        released_bytes.extend_from_slice(&ep.payload[payload_offset..payload_offset + payload_len]);
    }
    assert_eq!(released_bytes, pq_hello);

    // C7. Wrong SNI (`evil.attacker.com`) on the SAME learned IP -> BLOCKED permanently!
    let bad_sport = 10_011u16;
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            bad_sport,
            443,
            9000,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    assert_eq!(egress_sink.take_all().len(), 1); // SYN allowed before ClientHello

    let evil_hello = build_tls_client_hello("evil.attacker.com", 1400);
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            bad_sport,
            443,
            9001,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &evil_hello,
        )))
        .unwrap();
    sw.poll_once();
    assert!(
        egress_sink.is_empty(),
        "wrong SNI on same learned IP must emit zero bytes"
    );
    // Subsequent segment on that denied flow stays denied!
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            bad_sport,
            443,
            9001 + evil_hello.len() as u32,
            1,
            tcp_flags::ACK,
            65535,
            b"follow-up-data",
        )))
        .unwrap();
    sw.poll_once();
    assert!(egress_sink.is_empty());

    // C8. Plain HTTP/1.1 Host check on port 80 (matching Host allowed; wrong Host blocked)
    let http_sport = 10_012u16;
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            http_sport,
            80,
            100,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    assert_eq!(egress_sink.take_all().len(), 1);
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            http_sport,
            80,
            101,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            b"GET /health HTTP/1.1\r\nHost: api.example.com\r\n\r\n",
        )))
        .unwrap();
    sw.poll_once();
    assert_eq!(egress_sink.take_all().len(), 1);

    // Also verify dedicated ingress IP reply routes via region 3 (even outside egress_blocks!)
    dom_warden
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            dedicated_ip,
            allowed_dst,
            443,
            80,
            200,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw.poll_once();
    let ded_out = egress_sink.take_all();
    assert_eq!(ded_out.len(), 1);
    assert_eq!(ded_out[0].target_region_id, 3);

    // --- Part D: Export sealed HMAC token, reject forged/replayed tokens, survive switch restart! ---
    let sealed_token = sw.export_sealed_sandbox_state(dom_id).unwrap();
    let exported = sw.export_sandbox_state(dom_id).unwrap();
    assert_eq!(exported.learned_allowances.len(), 1);
    assert!(exported.flow_verdicts.iter().any(|fv| {
        fv.flow
            == FlowKey {
                src_ip: IpAddr::V4(pub_ip),
                dst_ip: IpAddr::V4(allowed_dst),
                src_port: flow_sport,
                dst_port: 443,
            }
            && fv.verdict
                == ExportedVerdict::Allowed {
                    domain: "api.example.com".into(),
                }
    }));

    // Simulate switch process crash & restart: drop `sw`, boot fresh `sw_restarted`!
    drop(sw);
    let egress_sink_after = Arc::new(CaptureEgressSink::new());
    let sw_restarted = cluster.spawn_switch(1, 1, None, Some(Arc::clone(&egress_sink_after)));

    // (1) Tampered / forged token MUST be rejected!
    let mut forged_token = sealed_token.clone();
    forged_token[10] ^= 0x40;
    let (dummy_port, _) = InMemoryNicPort::pair(64);
    let err = sw_restarted
        .register_sandbox(SandboxRegistration {
            job_id: dom_id,
            tenant_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: vec![],
            egress_policy: dom_policy.clone(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dummy_port),
            imported_state: Some(ImportedSandboxState::SealedToken(forged_token)),
        })
        .unwrap_err();
    assert!(matches!(
        err,
        SwitchError::InvalidStateToken(StateTokenError::InvalidMac)
    ));

    // (2) Token replayed under a different (wider) policy MUST be rejected!
    let (dummy_port2, _) = InMemoryNicPort::pair(64);
    let err_pol = sw_restarted
        .register_sandbox(SandboxRegistration {
            job_id: dom_id,
            tenant_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::allow_domains(["*.other.com"]),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dummy_port2),
            imported_state: Some(ImportedSandboxState::SealedToken(sealed_token.clone())),
        })
        .unwrap_err();
    assert!(matches!(
        err_pol,
        SwitchError::InvalidStateToken(StateTokenError::PolicyMismatch)
    ));

    // (3) Genuine worker re-registration with authentic sealed token succeeds and preserves state!
    let (_, dom_warden_restarted) = cluster.register_sandbox(
        &sw_restarted,
        dom_id,
        1,
        10,
        PlacementEpoch(1),
        100_000,
        vec![egress_block],
        vec![],
        dom_policy,
        RateLimits::UNLIMITED,
        Some(ImportedSandboxState::SealedToken(sealed_token)),
    );

    // Existing allowed flow passes immediately (no ClientHello re-sent!)
    dom_warden_restarted
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            flow_sport,
            443,
            99_000,
            1,
            tcp_flags::ACK,
            65535,
            b"post-restart-application-data",
        )))
        .unwrap();
    // Previously denied flow stays DENIED after restart!
    dom_warden_restarted
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            bad_sport,
            443,
            99_000,
            1,
            tcp_flags::ACK,
            65535,
            b"still-denied-after-restart",
        )))
        .unwrap();
    // New flow to previously learned IP succeeds WITHOUT re-querying DNS!
    dom_warden_restarted
        .tx_send(NicFrame::new_ip(build_ipv4_tcp_packet(
            pub_ip,
            allowed_dst,
            10_020,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    sw_restarted.poll_once();

    let after_pkts = egress_sink_after.take_all();
    assert_eq!(
        after_pkts.len(),
        2,
        "expected allowed-flow continuation + new SYN using surviving learned allowance, and 0 from denied flow"
    );
}

// ============================================================================
// 7. M6 Demo 7: Cross-Tenant Silent Drop, Forged Tunnel Header & Control Prefix
// ============================================================================

#[test]
fn t6_demo7_cross_tenant_silent_drop_forged_tunnel_and_control_prefix() {
    let cluster = TestCluster::new();

    // Bind an authenticated edge socket and an unauthenticated attacker socket
    let auth_edge = UdpSocket::bind("127.0.0.1:0").unwrap();
    let auth_edge_addr = auth_edge.local_addr().unwrap();
    let unauth_peer = UdpSocket::bind("127.0.0.1:0").unwrap();

    let sw1 = cluster.spawn_switch(1, 1, None, None);
    let mut sw2_cfg = SwitchConfig::new(2, 1, cluster.inter_region_key, cluster.policy_token_key);
    sw2_cfg.authenticated_edges.insert(auth_edge_addr);
    let sw2 = cluster.spawn_switch_with_config(sw2_cfg, None);

    let id_t1_a = JobId::new(1, 1); // Tenant 1, network 100 on sw1
    let id_t2_local = JobId::new(1, 2); // Tenant 2, network 200 on sw1
    let id_t2_remote = JobId::new(1, 3); // Tenant 2, network 200 on sw2

    let (ip_t1_a, warden_t1_a) = cluster.register_sandbox(
        &sw1,
        id_t1_a,
        1,
        100,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_t2_local, warden_t2_local) = cluster.register_sandbox(
        &sw1,
        id_t2_local,
        2,
        200,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_t2_remote, warden_t2_remote) = cluster.register_sandbox(
        &sw2,
        id_t2_remote,
        2,
        200,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );

    // 1. Same-worker cross-tenant probe -> DROPPED SILENTLY (0 frames to target, 0 ICMP/RST to sender!)
    warden_t1_a
        .tx_send(NicFrame::new_ip(build_ipv6_tcp_packet(
            ip_t1_a,
            ip_t2_local,
            5000,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();

    // 2. Cross-worker cross-tenant probe -> DROPPED SILENTLY at source switch (0 tunnel datagrams!)
    warden_t1_a
        .tx_send(NicFrame::new_ip(build_ipv6_tcp_packet(
            ip_t1_a,
            ip_t2_remote,
            5001,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();

    // 3. Sandbox trying to reach control-endpoint `/48` prefix (its own AND another sandbox's!)
    let ctrl_t2 = sw1.address_config().control_ipv6(id_t2_local);
    let ctrl_self = sw1.address_config().control_ipv6(id_t1_a);
    warden_t1_a
        .tx_send(NicFrame::new_ip(build_ipv6_tcp_packet(
            ip_t1_a,
            ctrl_t2,
            5002,
            2222,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();
    warden_t1_a
        .tx_send(NicFrame::new_ip(build_ipv6_tcp_packet(
            ip_t1_a,
            ctrl_self,
            5003,
            2222,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )))
        .unwrap();

    pump_switches(&[&sw1, &sw2], 10);

    // Verify silent drops (no existence oracle back to sender!)
    let mut rx_t1_a = Vec::new();
    let mut rx_t2_local = Vec::new();
    let mut rx_t2_remote = Vec::new();
    warden_t1_a.rx_recv_batch(&mut rx_t1_a, 16);
    warden_t2_local.rx_recv_batch(&mut rx_t2_local, 16);
    warden_t2_remote.rx_recv_batch(&mut rx_t2_remote, 16);
    assert!(
        rx_t1_a.is_empty(),
        "must never emit ICMP/RST oracle to sender"
    );
    assert!(rx_t2_local.is_empty());
    assert!(rx_t2_remote.is_empty());
    assert_eq!(sw1.stats().cross_tenant_drops, 2);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    assert_eq!(sw1.stats().control_prefix_drops, 2);

    // 4. Cross-tenant DNS query by sandbox ID -> NXDOMAIN (no existence oracle!)
    let dns_q = build_dns_query(
        77,
        &format_sandbox_internal_name(id_t2_remote),
        DNS_TYPE_AAAA,
    );
    warden_t1_a
        .tx_send(NicFrame::new_ip(build_ipv6_udp_packet(
            ip_t1_a,
            sw1.address_config().dns_ipv6,
            55000,
            53,
            &dns_q,
        )))
        .unwrap();
    sw1.poll_once();
    warden_t1_a.rx_recv_batch(&mut rx_t1_a, 16);
    assert_eq!(rx_t1_a.len(), 1);
    let p = parse_ip_packet(&rx_t1_a[0].payload).unwrap();
    let TransportMeta::Udp {
        payload_offset,
        payload_len,
        ..
    } = p.transport
    else {
        panic!("expected UDP DNS");
    };
    let dns_resp =
        DnsMessage::parse(&rx_t1_a[0].payload[payload_offset..payload_offset + payload_len])
            .unwrap();
    assert_eq!(dns_resp.rcode(), RCODE_NXDOMAIN);
    assert!(dns_resp.answers.is_empty());

    // 5. Forged tunnel packet with mismatched `network_id` directly targeting sw2 -> REJECTED at destination!
    let crypto_plain = TunnelCrypto {
        inter_region_key: cluster.inter_region_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let forged_payload =
        build_ipv6_udp_packet(ip_t1_a, ip_t2_remote, 5000, 5000, b"forged-cross-tenant");
    let forged_hdr = TunnelHeader::data(
        id_t2_remote,
        100, // Tenant 1 trying to reach Tenant 2 (network 200)!
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::NONE,
        forged_payload.len() as u32,
    );
    let forged_wire =
        encode_tunnel_datagram(forged_hdr, &forged_payload, &crypto_plain, &nonce_gen).unwrap();
    unauth_peer
        .send_to(&forged_wire, sw2.local_tunnel_addr())
        .unwrap();

    // 6. Unauthenticated peer injecting CONTROL_ENDPOINT packet -> REJECTED!
    let ctrl_payload = build_ipv6_tcp_packet(
        Ipv6Addr::new(0xfd00, 0, 0x00ff, 0, 0, 0, 0, 1),
        sw2.address_config().control_ipv6(id_t2_remote),
        40000,
        2222,
        1,
        0,
        tcp_flags::SYN,
        65535,
        b"exec-pty-hello",
    );
    let ctrl_hdr = TunnelHeader::data(
        id_t2_remote,
        0,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::CONTROL_ENDPOINT,
        ctrl_payload.len() as u32,
    );
    let ctrl_wire =
        encode_tunnel_datagram(ctrl_hdr, &ctrl_payload, &crypto_plain, &nonce_gen).unwrap();
    unauth_peer
        .send_to(&ctrl_wire, sw2.local_tunnel_addr())
        .unwrap();

    pump_switches(&[&sw2], 10);
    warden_t2_remote.rx_recv_batch(&mut rx_t2_remote, 16);
    assert!(rx_t2_remote.is_empty());
    assert_eq!(sw2.stats().cross_tenant_drops, 1);
    assert_eq!(sw2.stats().unauthenticated_control_drops, 1);

    // 7. Authenticated edge sending CONTROL_ENDPOINT packet -> DELIVERED with CONTROL_ENDPOINT flag!
    auth_edge
        .send_to(&ctrl_wire, sw2.local_tunnel_addr())
        .unwrap();
    pump_switches(&[&sw2], 10);
    warden_t2_remote.rx_recv_batch(&mut rx_t2_remote, 16);
    assert_eq!(rx_t2_remote.len(), 1);
    assert!(
        rx_t2_remote[0]
            .header
            .flags
            .contains(NicFrameFlags::CONTROL_ENDPOINT)
    );
    assert_eq!(rx_t2_remote[0].payload, ctrl_payload);
    assert_eq!(sw2.stats().control_endpoint_delivered, 1);
}

// ============================================================================
// 8. L4 Live Migration Cutover: Zero Double Delivery, Stragglers, Moved, Eviction
// ============================================================================

#[test]
fn l4_live_migration_cutover_zero_double_delivery_and_worker_eviction() {
    let cluster = TestCluster::new();
    let sw_src = cluster.spawn_switch(1, 1, None, None);
    let sw_dst = cluster.spawn_switch(2, 1, None, None);
    let sw_peer = cluster.spawn_switch(3, 1, None, None);

    let moving_id = JobId::new(2, 500);
    let peer_id = JobId::new(2, 501);

    let (moving_ip, src_warden) = cluster.register_sandbox(
        &sw_src,
        moving_id,
        1,
        55,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (peer_ip, peer_warden) = cluster.register_sandbox(
        &sw_peer,
        peer_id,
        1,
        55,
        PlacementEpoch(1),
        100_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );

    let make_pkt = |n: u32| -> Vec<u8> {
        let mut payload = b"MSG-".to_vec();
        payload.extend_from_slice(&n.to_be_bytes());
        build_ipv6_udp_packet(peer_ip, moving_ip, 30000, 40000, &payload)
    };
    let extract_id = |frame: &NicFrame| -> u32 {
        let p = parse_ip_packet(&frame.payload).unwrap();
        let TransportMeta::Udp {
            payload_offset,
            payload_len,
            ..
        } = p.transport
        else {
            panic!("expected UDP");
        };
        let body = &frame.payload[payload_offset..payload_offset + payload_len];
        assert_eq!(&body[..4], b"MSG-");
        u32::from_be_bytes(body[4..8].try_into().unwrap())
    };

    // Step 1: Peer sends packets 0..6 -> delivered to source RX ring on sw_src.
    //         This also warms sw_peer's location cache with (worker 1, epoch 1).
    for n in 0u32..6 {
        peer_warden.tx_send(NicFrame::new_ip(make_pkt(n))).unwrap();
    }
    pump_switches(&[&sw_peer, &sw_src], 20);
    assert_eq!(src_warden.rx_producer_idx(), 6);
    assert_eq!(
        sw_peer.cached_location(moving_id).unwrap().worker_id,
        sw_src.worker_id()
    );

    // Step 2: Source warden peeks packets 0..6, processes ONLY [0, 1, 2], parks at
    //         batch boundary, and publishes exact rx_consumer_idx = 3!
    let mut peeked = Vec::new();
    assert_eq!(src_warden.rx_peek_batch(0, &mut peeked, 6), 6);
    let mut consumed_total: Vec<u32> = peeked[..3].iter().map(extract_id).collect();
    assert_eq!(consumed_total, vec![0, 1, 2]);
    src_warden.publish_rx_consumer_idx(3);
    assert_eq!(src_warden.rx_consumer_idx(), 3);

    // Step 3: Target sw_dst prepares move-in for epoch 2.
    sw_dst
        .prepare_move_in(
            moving_id,
            PlacementEpoch(2),
            55,
            0,
            MeshSet::EMPTY,
            Some(sw_src.local_tunnel_addr()),
        )
        .unwrap();

    // Step 4: Source sw_src executes begin_move_out from published rx_consumer_idx = 3 ->
    //         drains ONLY [3, 4, 5] and tunnels them to sw_dst at epoch 2!
    let move_out = sw_src
        .begin_move_out(
            moving_id,
            src_warden.rx_consumer_idx(),
            sw_dst.worker_id(),
            sw_dst.local_tunnel_addr(),
            sw_dst.region_id(),
            PlacementEpoch(2),
        )
        .unwrap();
    assert_eq!(move_out.drained_frames, 3);
    pump_switches(&[&sw_dst], 10);
    assert_eq!(sw_dst.stats().move_in_buffered_frames, 3);

    // Step 5: Peer sends straggler packet 6 while its cache is STILL stale (worker 1, epoch 1)!
    //         sw_src forwards straggler 6 to sw_dst (epoch 2) AND sends `Moved` back to sw_peer!
    peer_warden.tx_send(NicFrame::new_ip(make_pkt(6))).unwrap();
    pump_switches(&[&sw_peer, &sw_src, &sw_dst], 20);

    assert_eq!(sw_src.stats().move_out_stragglers_forwarded, 1);
    assert_eq!(sw_src.stats().moved_control_sent, 1);
    assert_eq!(sw_peer.stats().moved_control_received, 1);
    assert_eq!(sw_dst.stats().move_in_buffered_frames, 4);

    // Verify sw_peer's cache advanced automatically to worker 2, epoch 2!
    let updated_loc = sw_peer.cached_location(moving_id).unwrap();
    assert_eq!(updated_loc.worker_id, sw_dst.worker_id());
    assert_eq!(updated_loc.worker_addr, sw_dst.local_tunnel_addr());
    assert_eq!(updated_loc.epoch, PlacementEpoch(2));

    // Step 6: Target warden attaches on sw_dst -> receives buffered [3, 4, 5, 6] in exact order!
    let (dst_port, dst_warden) = InMemoryNicPort::pair(2048);
    let move_in = sw_dst
        .attach_moved_sandbox(SandboxRegistration {
            job_id: moving_id,
            tenant_id: 1,
            network_id: 55,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: Some(ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .unwrap();
    assert_eq!(move_in.sandbox_ipv6, moving_ip);
    assert_eq!(move_in.delivered_buffered_frames, 4);

    // Step 7: Peer sends packet 7 -> routes DIRECTLY to sw_dst (sw_src sees 0 new packets)!
    let src_rx_before = sw_src.stats().tunnel_rx_datagrams;
    peer_warden.tx_send(NicFrame::new_ip(make_pkt(7))).unwrap();
    pump_switches(&[&sw_peer, &sw_src, &sw_dst], 15);
    assert_eq!(
        sw_src.stats().tunnel_rx_datagrams,
        src_rx_before,
        "after Moved update, peer must send directly to target switch"
    );

    let mut target_frames = Vec::new();
    dst_warden.rx_recv_batch(&mut target_frames, 16);
    let target_ids: Vec<u32> = target_frames.iter().map(extract_id).collect();
    assert_eq!(target_ids, vec![3, 4, 5, 6, 7]);

    // Total across source + target = exact [0, 1, 2, 3, 4, 5, 6, 7] -> ZERO duplicates, ZERO gaps!
    consumed_total.extend(target_ids);
    assert_eq!(consumed_total, vec![0, 1, 2, 3, 4, 5, 6, 7]);

    // Step 8: Stale epoch 1 packet arriving directly at sw_dst is rejected!
    let stale_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let crypto_plain = TunnelCrypto {
        inter_region_key: cluster.inter_region_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let stale_pkt = make_pkt(99);
    let stale_hdr = TunnelHeader::data(
        moving_id,
        55,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::NONE,
        stale_pkt.len() as u32,
    );
    let stale_wire =
        encode_tunnel_datagram(stale_hdr, &stale_pkt, &crypto_plain, &nonce_gen).unwrap();
    stale_sender
        .send_to(&stale_wire, sw_dst.local_tunnel_addr())
        .unwrap();
    pump_switches(&[&sw_dst], 10);
    assert_eq!(sw_dst.stats().stale_epoch_drops, 1);

    // Step 9: Departed-worker membership event evicts stale cache immediately (long before TTL)!
    assert!(sw_peer.cached_location(moving_id).is_some());
    let evicted = sw_peer.on_worker_departed(sw_dst.worker_id());
    assert_eq!(evicted, 1);
    assert!(sw_peer.cached_location(moving_id).is_none());
}

// ============================================================================
// 9. Lease Expiration Fencing, Token-Bucket Rate Limiting & CLI Self-Check
// ============================================================================

#[test]
fn t6_lease_fencing_rate_limits_and_cli_self_check() {
    let cluster = TestCluster::new();
    cluster.clock.set_ms(1_000);
    let sw = cluster.spawn_switch(1, 1, None, None);

    let id_a = JobId::new(3, 1);
    let id_b = JobId::new(3, 2);

    let (ip_a, warden_a) = cluster.register_sandbox(
        &sw,
        id_a,
        1,
        10,
        PlacementEpoch(1),
        2_000, // expires at t = 2_000 ms
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits {
            bytes_per_sec: 500,
            burst_bytes: 500,
            packets_per_sec: 2,
            burst_packets: 2,
        },
        None,
    );
    let (ip_b, warden_b) = cluster.register_sandbox(
        &sw,
        id_b,
        1,
        10,
        PlacementEpoch(1),
        10_000,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );

    let pkt_ab = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"hello");
    let pkt_ba = build_ipv6_udp_packet(ip_b, ip_a, 5000, 4000, b"reply");

    // Within rate-limit burst (2 packets) and valid lease (t=1000 < 2000): 2 pass, 3rd rate-limited!
    warden_a.tx_send(NicFrame::new_ip(pkt_ab.clone())).unwrap();
    warden_a.tx_send(NicFrame::new_ip(pkt_ab.clone())).unwrap();
    warden_a.tx_send(NicFrame::new_ip(pkt_ab.clone())).unwrap();
    sw.poll_once();

    let mut rx_b = Vec::new();
    warden_b.rx_recv_batch(&mut rx_b, 16);
    assert_eq!(rx_b.len(), 2);
    assert_eq!(sw.stats().rate_limited_drops, 1);

    // Advance monotonic clock to t = 2_000 (lease expired!) -> BOTH TX and RX fenced immediately!
    cluster.clock.set_ms(2_000);
    warden_a.tx_send(NicFrame::new_ip(pkt_ab.clone())).unwrap();
    warden_b.tx_send(NicFrame::new_ip(pkt_ba.clone())).unwrap();
    sw.poll_once();

    rx_b.clear();
    let mut rx_a = Vec::new();
    warden_b.rx_recv_batch(&mut rx_b, 16);
    warden_a.rx_recv_batch(&mut rx_a, 16);
    assert!(rx_b.is_empty(), "expired sandbox TX must be fenced");
    assert!(rx_a.is_empty(), "expired sandbox RX must be fenced");
    assert!(sw.stats().lease_fenced_drops >= 2);

    // Renew lease to t = 5_000 -> TX and RX immediately resume!
    sw.update_lease_deadline(id_a, 5_000).unwrap();
    warden_a.tx_send(NicFrame::new_ip(pkt_ab)).unwrap();
    warden_b.tx_send(NicFrame::new_ip(pkt_ba)).unwrap();
    sw.poll_once();

    warden_b.rx_recv_batch(&mut rx_b, 16);
    warden_a.rx_recv_batch(&mut rx_a, 16);
    assert_eq!(rx_b.len(), 1);
    assert_eq!(rx_a.len(), 1);

    // Verify CLI entrypoint (`run_cli`) usable by both main.rs and rvisor-worker --personality switch
    let cli_args: Vec<String> = vec![
        "--self-check".into(),
        "--worker-id".into(),
        "9".into(),
        "--region-id".into(),
        "2".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
    ];
    run_cli(&cli_args).expect("CLI self-check must pass");
}

struct SwitchChild(Child);

impl SwitchChild {
    fn start(dir: &TempDirGuard, args: &[&str]) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_rvisor-worker-switch"))
                .current_dir(&dir.0)
                .args(args)
                .stdout(fs::File::create(dir.0.join("stdout")).unwrap())
                .stderr(fs::File::create(dir.0.join("stderr")).unwrap())
                .spawn()
                .unwrap(),
        )
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "switch did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for SwitchChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn assert_ready(stdout: &str) {
    let bound: SocketAddr = stdout
        .strip_prefix("rvisor-worker-switch ready worker_id=1 region_id=1 tunnel=")
        .unwrap()
        .trim_end()
        .parse()
        .unwrap();
    assert_eq!(bound.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(bound.port(), 0);
}

#[test]
fn switch_cli_self_check_binds_without_a_key() {
    let dir = TempDirGuard::new("self-check");
    let mut child = SwitchChild::start(&dir, &["--self-check"]);
    assert!(child.wait_for_exit(Duration::from_secs(10)).success());
    assert_ready(&fs::read_to_string(dir.0.join("stdout")).unwrap());
}

fn assert_key_refusal(dir: &TempDirGuard, args: &[&str], reason: &str) {
    let mut child = SwitchChild::start(dir, args);
    assert!(!child.wait_for_exit(Duration::from_secs(2)).success());
    assert!(fs::read(dir.0.join("stdout")).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(dir.0.join("stderr")).unwrap(),
        format!("rvisor-worker-switch error: {reason}\n")
    );
}

#[test]
fn switch_cli_requires_a_key_before_serving() {
    let dir = TempDirGuard::new("no-key");
    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let listen = occupied.local_addr().unwrap().to_string();
    assert_key_refusal(
        &dir,
        &["--listen", &listen],
        "--tunnel-key-file is required to start the switch",
    );
}

#[test]
fn switch_cli_refuses_unreadable_and_malformed_key_files() {
    let dir = TempDirGuard::new("bad-key");
    let path = dir.0.join("key");
    let os_error = fs::File::open(&path).unwrap_err();
    assert_key_refusal(
        &dir,
        &["--tunnel-key-file", "key"],
        &format!("cannot read --tunnel-key-file: {os_error}"),
    );

    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let listen = occupied.local_addr().unwrap().to_string();
    fs::write(path, "4g".repeat(32)).unwrap();
    assert_key_refusal(
        &dir,
        &["--listen", &listen, "--tunnel-key-file", "key"],
        "--tunnel-key-file contains a non-hex character",
    );
}

#[test]
fn switch_cli_refuses_fifo_and_directory_key_paths() {
    let dir = TempDirGuard::new("non-regular");
    assert!(
        Command::new("mkfifo")
            .arg(dir.0.join("fifo"))
            .status()
            .unwrap()
            .success()
    );
    for path in ["fifo", "."] {
        assert_key_refusal(
            &dir,
            &["--tunnel-key-file", path],
            "--tunnel-key-file must be a regular file",
        );
    }
}

#[test]
fn switch_cli_serves_with_a_key_file() {
    let dir = TempDirGuard::new("with-key");
    let key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    fs::write(dir.0.join("key"), format!("{key}\n")).unwrap();
    let mut child = SwitchChild::start(&dir, &["--tunnel-key-file", "key"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stdout = fs::read_to_string(dir.0.join("stdout")).unwrap();
        assert!(child.0.try_wait().unwrap().is_none(), "switch exited");
        if stdout.ends_with('\n') {
            assert_ready(&stdout);
            assert!(fs::read(dir.0.join("stderr")).unwrap().is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "no ready line");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ============================================================================
// 10. Built-In Benchmarks (run with `--nocapture` for measured numbers)
// ============================================================================

#[test]
fn bench_switch_dataplane_and_policy_numbers() {
    let cluster = TestCluster::new();

    // 1. Local same-worker 64 KiB GSO forwarding throughput
    let sw_local = cluster.spawn_switch(10, 1, None, None);
    let (ip_l1, w_l1) = cluster.register_sandbox(
        &sw_local,
        JobId::new(1, 1),
        1,
        1,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_l2, w_l2) = cluster.register_sandbox(
        &sw_local,
        JobId::new(1, 2),
        1,
        1,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let payload_64k = vec![0x42u8; 65_536];
    let gso_local = NicFrame::new_gso_tcp(
        build_ipv6_tcp_packet(
            ip_l1,
            ip_l2,
            4000,
            5000,
            1,
            1,
            tcp_flags::ACK,
            65535,
            &payload_64k,
        ),
        1460,
        true,
    );
    const LOCAL_ITERS: usize = 512;
    let mut rx_sink = Vec::with_capacity(64);
    let t0 = Instant::now();
    for _ in 0..LOCAL_ITERS {
        w_l1.tx_send(gso_local.clone()).unwrap();
        sw_local.poll_sandbox_tx();
        rx_sink.clear();
        w_l2.rx_recv_batch(&mut rx_sink, 64);
    }
    let local_dt = t0.elapsed();
    let local_bytes = (LOCAL_ITERS * payload_64k.len()) as f64;
    let local_gbps = (local_bytes * 8.0) / local_dt.as_secs_f64() / 1e9;
    let local_ns_per_frame = local_dt.as_nanos() as f64 / LOCAL_ITERS as f64;

    // 2. Cross-switch real UDP tunnel GSO segmentation + GRO coalescing throughput (32 KiB frames)
    let sw_r1 = cluster.spawn_switch(11, 1, None, None);
    let sw_r2 = cluster.spawn_switch(12, 1, None, None);
    let (ip_r1, w_r1) = cluster.register_sandbox(
        &sw_r1,
        JobId::new(2, 1),
        1,
        2,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_r2, w_r2) = cluster.register_sandbox(
        &sw_r2,
        JobId::new(2, 2),
        1,
        2,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let payload_32k = vec![0x55u8; 32_768];
    const TUNNEL_ITERS: usize = 64;
    let t1 = Instant::now();
    let mut seq = 1u32;
    let mut total_rx_bytes = 0usize;
    for _ in 0..TUNNEL_ITERS {
        let pkt = build_ipv6_tcp_packet(
            ip_r1,
            ip_r2,
            4100,
            5100,
            seq,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &payload_32k,
        );
        seq = seq.wrapping_add(payload_32k.len() as u32);
        w_r1.tx_send(NicFrame::new_gso_tcp(pkt, 1440, true))
            .unwrap();
        sw_r1.poll_sandbox_tx();
        for _ in 0..40 {
            sw_r2.poll_tunnel_rx();
            rx_sink.clear();
            w_r2.rx_recv_batch(&mut rx_sink, 64);
            for f in &rx_sink {
                if let Some(p) = parse_ip_packet_with_gso(&f.payload, false)
                    && let TransportMeta::Tcp { payload_len, .. } = p.transport
                {
                    total_rx_bytes += payload_len;
                }
            }
            if total_rx_bytes >= (seq - 1) as usize {
                break;
            }
        }
    }
    let tunnel_dt = t1.elapsed();
    let tunnel_mbps = (total_rx_bytes as f64 * 8.0) / tunnel_dt.as_secs_f64() / 1e6;

    // 3. Inter-region ChaCha20-Poly1305 encrypted UDP tunnel throughput
    let sw_e1 = cluster.spawn_switch(13, 1, None, None);
    let sw_e2 = cluster.spawn_switch(14, 2, None, None);
    let (ip_e1, w_e1) = cluster.register_sandbox(
        &sw_e1,
        JobId::new(3, 1),
        1,
        3,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let (ip_e2, w_e2) = cluster.register_sandbox(
        &sw_e2,
        JobId::new(3, 2),
        1,
        3,
        PlacementEpoch(1),
        u64::MAX,
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        RateLimits::UNLIMITED,
        None,
    );
    let enc_pkt = build_ipv6_udp_packet(ip_e1, ip_e2, 7000, 8000, &vec![0x99u8; 1400]);
    const ENC_ITERS: usize = 500;
    let t2 = Instant::now();
    let mut enc_rx = 0usize;
    for _ in 0..ENC_ITERS {
        w_e1.tx_send(NicFrame::new_ip(enc_pkt.clone())).unwrap();
        sw_e1.poll_sandbox_tx();
        sw_e2.poll_tunnel_rx();
        rx_sink.clear();
        enc_rx += w_e2.rx_recv_batch(&mut rx_sink, 64);
    }
    for _ in 0..20 {
        if enc_rx >= ENC_ITERS {
            break;
        }
        sw_e2.poll_tunnel_rx();
        rx_sink.clear();
        enc_rx += w_e2.rx_recv_batch(&mut rx_sink, 64);
    }
    let enc_dt = t2.elapsed();
    let enc_mbps = ((enc_rx * 1400) as f64 * 8.0) / enc_dt.as_secs_f64() / 1e6;

    // 4. Switch-side SNI first-flight inspection latency & remembered-verdict overhead
    let mut engine = rvisor_worker_switch::SandboxPolicyEngine::new(EgressPolicy::allow_domains([
        "*.example.com",
    ]));
    let src_v4 = Ipv4Addr::new(198, 51, 100, 1);
    let dst_v4 = Ipv4Addr::new(93, 184, 216, 34);
    engine.record_learned_allowance(IpAddr::V4(dst_v4), "api.example.com", u64::MAX);
    let pq_ch = build_tls_client_hello("api.example.com", 2048);

    const SNI_FLOWS: u16 = 500;
    let t3 = Instant::now();
    for i in 0..SNI_FLOWS {
        let sport = 20_000 + i;
        let syn = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            100,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        let ps = parse_ip_packet(&syn).unwrap();
        let _ = engine.evaluate_egress(&ps, syn, 1_000);
        let p1 = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            101,
            1,
            tcp_flags::ACK,
            65535,
            &pq_ch[..1200],
        );
        let pp1 = parse_ip_packet(&p1).unwrap();
        let _ = engine.evaluate_egress(&pp1, p1, 1_000);
        let p2 = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            101 + 1200,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &pq_ch[1200..],
        );
        let pp2 = parse_ip_packet(&p2).unwrap();
        assert!(matches!(
            engine.evaluate_egress(&pp2, p2, 1_000),
            rvisor_worker_switch::EgressDecision::Allow(_)
        ));
    }
    let sni_dt = t3.elapsed();
    let sni_us_per_flow = sni_dt.as_secs_f64() * 1e6 / SNI_FLOWS as f64;

    // Remembered-verdict steady-state packet check
    let steady_pkt = build_ipv4_tcp_packet(
        src_v4,
        dst_v4,
        20_000,
        443,
        5000,
        1,
        tcp_flags::ACK,
        65535,
        &[0x11u8; 1400],
    );
    let steady_parsed = parse_ip_packet(&steady_pkt).unwrap();
    // The switch refuses its denied destinations before the policy: a worker's listen address
    // and three control-plane addresses, as the worker will configure it.
    let mut deny_cfg = SwitchConfig::new(16, 1, [0u8; 32], [0u8; 32]);
    for port in [7000, 7001, 7002, 7003] {
        deny_cfg.deny_egress(SocketAddr::from((Ipv4Addr::new(10, 0, 0, 5), port)));
    }
    const STEADY_ITERS: usize = 50_000;
    let t4 = Instant::now();
    for _ in 0..STEADY_ITERS {
        assert!(
            std::hint::black_box(&deny_cfg)
                .refused_egress(&steady_parsed)
                .is_none()
        );
        let _ = engine.evaluate_egress(&steady_parsed, steady_pkt.clone(), 1_000);
    }
    let steady_ns_per_pkt = t4.elapsed().as_nanos() as f64 / STEADY_ITERS as f64;

    // 5. Sandbox registration latency (10,000 sandboxes, zero host netns/veth)
    let sw_reg = cluster.spawn_switch(15, 1, None, None);
    const REG_N: usize = 10_000;
    let reg_nics: Vec<Arc<dyn NicPort>> = (0..REG_N)
        .map(|_| Arc::new(InMemoryNicPort::pair(8).0) as Arc<dyn NicPort>)
        .collect();
    let t5 = Instant::now();
    for (i, nic) in reg_nics.into_iter().enumerate() {
        sw_reg
            .register_sandbox(SandboxRegistration {
                job_id: JobId::new((i % 64) as u16, (i as u64) + 1),
                tenant_id: (i % 100) as u64,
                network_id: (i % 100) as u64,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic,
                imported_state: None,
            })
            .unwrap();
    }
    let reg_dt = t5.elapsed();
    let reg_us_per_sb = reg_dt.as_secs_f64() * 1e6 / REG_N as f64;

    println!("=== rvisor-worker-switch Benchmark Results ===");
    println!(
        "  local 64 KiB GSO forwarding:      {local_gbps:.2} Gbps ({local_ns_per_frame:.0} ns/64KiB-frame)"
    );
    println!(
        "  cross-switch UDP GSO/GRO (32KiB): {tunnel_mbps:.1} Mbps ({total_rx_bytes} bytes verified)"
    );
    println!(
        "  inter-region ChaCha20-Poly1305:   {enc_mbps:.1} Mbps ({enc_rx}/{ENC_ITERS} x 1400B UDP)"
    );
    println!("  PQ 2 KiB split-SNI inspection:    {sni_us_per_flow:.2} us/flow");
    println!("  remembered-verdict steady-state:  {steady_ns_per_pkt:.1} ns/pkt");
    println!(
        "  sandbox registration (10k):       {reg_us_per_sb:.2} us/sandbox ({:.2} ms total)",
        reg_dt.as_secs_f64() * 1e3
    );

    assert_eq!(sw_reg.registered_sandbox_count(), REG_N);
    assert_eq!(total_rx_bytes, TUNNEL_ITERS * payload_32k.len());
    assert_eq!(enc_rx, ENC_ITERS);
}
