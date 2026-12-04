#![forbid(unsafe_code)]

//! Permanent acceptance and stress tests for Wave 3A (`SharedMemNicPort`,
//! `WardenShmNicHandle`, `StandbyWardenShmNic`) backed by `rvisor-ring`.

use std::collections::VecDeque;
use std::net::{Ipv6Addr, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::wire::{
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::{DEFAULT_SPIN_ITERS, RingConfig, RingError, RingPair, RingPairConfig};
use rvisor_worker_switch::{
    EgressPolicy, ImportedSandboxState, InMemoryAliasDirectory, InMemoryLocationDirectory,
    LocationEntry, MAX_NIC_PAYLOAD_LEN, ManualClock, MeshSet, MockUpstreamResolver,
    NIC_PROTOCOL_VERSION, NicError, NicFrame, NicFrameFlags, NicPort, RateLimits,
    SHM_NIC_DEFAULT_CAPACITY, SHM_NIC_MAX_MSG_LEN, SandboxRegistration, SharedMemNicPort,
    ShmNicError, Switch, SwitchConfig, TransportMeta, UdpTunnelTransport, VirtNicFrameHeader,
    WardenNicDriver, WardenNicPumpConfig, WardenNicPumpStats, WardenShmNicHandle, WardenShmNicPump,
    build_ipv4_tcp_packet, build_ipv6_tcp_packet, build_ipv6_udp_packet, decode_shm_frame,
    default_shm_nic_ring_config, encode_shm_frame, nic_frame_from_meta, nic_frame_meta_from_header,
    nic_frame_to_meta, parse_ip_packet, tcp_flags,
};

static TEMP_CTR: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEMP_CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-shm-nic-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create unique temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ShmCluster {
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    inter_region_key: [u8; 32],
    policy_token_key: [u8; 32],
}

impl ShmCluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
            aliases: Arc::new(InMemoryAliasDirectory::new()),
            upstream: Arc::new(MockUpstreamResolver::new()),
            clock: Arc::new(ManualClock::new(10_000)),
            inter_region_key: [0x5Au8; 32],
            policy_token_key: [0xC3u8; 32],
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

    fn register_shm_sandbox(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        epoch: PlacementEpoch,
    ) -> (Ipv6Addr, Arc<SharedMemNicPort>, WardenShmNicHandle) {
        let (port, warden) = SharedMemNicPort::pair().expect("create shm nic pair");
        let port = Arc::new(port);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch,
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::clone(&port) as Arc<dyn NicPort>,
                imported_state: None,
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
        (ipv6, port, warden)
    }
}

fn pump_switches(switches: &[&Switch], rounds: usize) {
    for _ in 0..rounds {
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if work == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

// ============================================================================
// 1. Bidirectional 64 KiB GSO/GRO Transfer (Local Pair + SCM_RIGHTS + SO_PEERCRED)
// ============================================================================

#[test]
fn shm_nic_bidirectional_64k_gso_gro_pair_and_scm_rights_peercred() {
    // --- Part A: Local pair with full 64 KiB TCP GSO + IPv6/TCP headers & max headroom ---
    let (port, mut warden) = SharedMemNicPort::pair().expect("create shm nic pair");
    assert_eq!(port.rx_capacity(), SHM_NIC_DEFAULT_CAPACITY);
    assert_eq!(port.tx_capacity(), SHM_NIC_DEFAULT_CAPACITY);
    assert_eq!(port.rx_max_msg_len(), SHM_NIC_MAX_MSG_LEN);
    assert_eq!(port.tx_max_msg_len(), SHM_NIC_MAX_MSG_LEN);

    let payload_64k: Vec<u8> = (0..65_536usize)
        .map(|i| (i.wrapping_mul(37) ^ (i >> 7)) as u8)
        .collect();
    let src_v6 = Ipv6Addr::new(0xfd00, 0x1000, 0, 0, 0, 0, 0, 1);
    let dst_v6 = Ipv6Addr::new(0xfd00, 0x1000, 0, 0, 0, 0, 0, 2);

    // IPv6 (40 B) + TCP (20 B) + 65,536 B TCP payload = 65,596 B > NIC_MAX_GSO_PAYLOAD_LEN (65,536)!
    let gso_v6_pkt = build_ipv6_tcp_packet(
        src_v6,
        dst_v6,
        42000,
        8080,
        10_000,
        20_000,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &payload_64k,
    );
    assert_eq!(gso_v6_pkt.len(), 65_536 + 60);

    let mut gso_frame = NicFrame::new_gso_tcp(gso_v6_pkt.clone(), 1440, true);
    gso_frame.header.csum_start = 40;
    gso_frame.header.csum_offset = 16;

    // Warden -> Switch TX
    let seq0 = warden.tx_send(&gso_frame).expect("tx send 64k GSO");
    assert_eq!(seq0, 0);

    // Also send v2 frame with maximum MAX_NIC_PAYLOAD_LEN (65,536 + 256 = 65,792 B)
    let max_payload: Vec<u8> = (0..MAX_NIC_PAYLOAD_LEN)
        .map(|i| (i.wrapping_mul(17) & 0xFF) as u8)
        .collect();
    let max_frame = NicFrame::new_gso_tcp(max_payload.clone(), 1440, true);
    let seq1 = warden.tx_send(&max_frame).expect("tx send max payload v2");
    assert_eq!(seq1, 1);

    // v1 frames must be rejected under pre-1.0 v2-only RVNC.
    let mut v1_frame = NicFrame::new_ip(b"legacy-v1".to_vec());
    v1_frame.header.version = 1;
    assert!(matches!(
        warden.tx_send(&v1_frame),
        Err(ShmNicError::InvalidFrame(NicError::UnsupportedVersion(1)))
    ));

    let mut tx_batch = Vec::new();
    assert_eq!(port.tx_dequeue_batch(&mut tx_batch, 8), 2);
    assert_eq!(tx_batch[0].header.version, NIC_PROTOCOL_VERSION);
    assert_eq!(tx_batch[0].header.seq, 0);
    assert_eq!(tx_batch[0].header.gso_mss, 1440);
    assert_eq!(tx_batch[0].header.csum_start, 40);
    assert_eq!(tx_batch[0].header.csum_offset, 16);
    assert!(tx_batch[0].header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert!(
        tx_batch[0]
            .header
            .flags
            .contains(NicFrameFlags::CSUM_TX_PARTIAL)
    );
    assert_eq!(tx_batch[0].payload, gso_v6_pkt);

    assert_eq!(tx_batch[1].header.version, NIC_PROTOCOL_VERSION);
    assert_eq!(tx_batch[1].header.seq, 1);
    assert_eq!(tx_batch[1].payload.len(), MAX_NIC_PAYLOAD_LEN);
    assert_eq!(tx_batch[1].payload, max_payload);

    // Switch -> Warden RX with GRO_COALESCED + CSUM_RX_VERIFIED on full 64 KiB IPv6/TCP packet
    let mut gro_rx = NicFrame::new_ip(gso_v6_pkt.clone());
    gro_rx.header.flags = NicFrameFlags::GRO_COALESCED.union(NicFrameFlags::CSUM_RX_VERIFIED);
    let rx_cursor_before = port.rx_enqueue(gro_rx).expect("rx enqueue 64k GRO");
    assert_eq!(rx_cursor_before, 0);
    assert!(port.rx_producer_idx() > 65_596);

    let got_rx = warden.try_recv().expect("warden recv 64k GRO");
    assert!(
        got_rx
            .header
            .flags
            .contains(NicFrameFlags::GRO_COALESCED.union(NicFrameFlags::CSUM_RX_VERIFIED))
    );
    assert_eq!(got_rx.payload, gso_v6_pkt);
    assert_eq!(warden.rx_consumer_idx(), port.rx_producer_idx());

    // Zero-allocation `try_recv_into` / `recv_blocking_into` on both switch and warden
    let mut reuse_buf = Vec::new();
    warden.tx_send(&gso_frame).expect("tx send for recv_into");
    let tx_hdr = port
        .try_recv_into(&mut reuse_buf)
        .expect("switch try_recv_into");
    assert_eq!(tx_hdr.gso_mss, 1440);
    assert_eq!(reuse_buf, gso_v6_pkt);

    port.try_send(&gso_frame).expect("rx send for recv_into");
    let rx_hdr = warden
        .recv_blocking_into(&mut reuse_buf, Some(Duration::from_secs(2)))
        .expect("warden recv_blocking_into");
    assert_eq!(rx_hdr.gso_mss, 1440);
    assert_eq!(reuse_buf, gso_v6_pkt);

    // --- Part B: Interop with `rvisor_kernel_net::wire::NicFrameMeta` ---
    let pkt_v6_64k_total = build_ipv6_tcp_packet(
        src_v6,
        dst_v6,
        5000,
        443,
        1,
        1,
        tcp_flags::ACK,
        65535,
        &vec![0x33u8; NIC_MAX_GSO_PAYLOAD_LEN as usize - 60],
    );
    assert_eq!(pkt_v6_64k_total.len(), NIC_MAX_GSO_PAYLOAD_LEN as usize);
    let meta = NicFrameMeta::new(
        NIC_FLAG_TX_CSUM | NIC_FLAG_GSO | NIC_FLAG_EGRESS,
        1448,
        NIC_MAX_GSO_PAYLOAD_LEN,
    );
    warden
        .tx_send_meta(meta, &pkt_v6_64k_total)
        .expect("tx send NicFrameMeta 64k");
    let decoded_meta_frame = port.try_recv().expect("switch decode NicFrameMeta");
    assert!(
        decoded_meta_frame
            .header
            .flags
            .contains(NicFrameFlags::GSO_TCP_V6)
    );
    assert!(
        decoded_meta_frame
            .header
            .flags
            .contains(NicFrameFlags::CSUM_TX_PARTIAL)
    );
    assert_eq!(decoded_meta_frame.header.gso_mss, 1448);
    assert_eq!(decoded_meta_frame.payload, pkt_v6_64k_total);

    // Bidirectional conversion helpers (IPv4 + control + dedicated ingress)
    let v4_pkt = build_ipv4_tcp_packet(
        std::net::Ipv4Addr::new(198, 51, 100, 1),
        std::net::Ipv4Addr::new(203, 0, 113, 2),
        1234,
        443,
        1,
        1,
        tcp_flags::ACK,
        65535,
        &[0x77u8; 4096],
    );
    let v4_frame = NicFrame::new_gso_tcp(v4_pkt.clone(), 1460, false);
    let v4_meta = nic_frame_to_meta(&v4_frame, true).expect("convert to NicFrameMeta");
    assert_eq!(
        v4_meta.flags,
        NIC_FLAG_TX_CSUM | NIC_FLAG_GSO | NIC_FLAG_EGRESS
    );
    assert_eq!(v4_meta.gso_mss, 1460);
    let roundtrip = nic_frame_from_meta(v4_meta, v4_pkt).expect("convert back to NicFrame");
    assert!(roundtrip.header.flags.contains(NicFrameFlags::GSO_TCP_V4));
    assert_eq!(roundtrip.header.gso_mss, 1460);

    let ctrl_hdr = VirtNicFrameHeader::new(
        NicFrameFlags::CONTROL_ENDPOINT
            .union(NicFrameFlags::DEDICATED_INGRESS)
            .union(NicFrameFlags::CSUM_RX_VERIFIED),
        128,
        0,
    );
    let ctrl_meta = nic_frame_meta_from_header(&ctrl_hdr, false).expect("control meta");
    assert_eq!(
        ctrl_meta.flags,
        NIC_FLAG_CONTROL_ENDPOINT | NIC_FLAG_DEDICATED_INGRESS | NIC_FLAG_RX_CSUM
    );

    // Payloads > 65_536 B fail NicFrameMeta (65_536 limit) while VirtNicFrameHeader supports 65_792 B.
    assert!(matches!(
        nic_frame_to_meta(&gso_frame, false),
        Err(ShmNicError::Ring(RingError::MessageTooLarge { .. }))
    ));

    // --- Part C: Cross-socket SCM_RIGHTS attach + SO_PEERCRED in a fresh unique temp dir ---
    let tmp = TempDirGuard::new("scm-rights");
    let sock_path = tmp.path().join("switch-nic.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");

    let sock_path_client = sock_path.clone();
    let expected_gso = gso_v6_pkt.clone();
    let warden_thread = thread::spawn(move || {
        let stream = UnixStream::connect(&sock_path_client).expect("connect unix socket");
        let mut w =
            WardenShmNicHandle::attach_from_peer_default(&stream).expect("attach from peer");
        let cred = w.peer_cred().expect("warden SO_PEERCRED");
        assert_eq!(cred.pid, std::process::id() as i32);

        // Send 64 KiB GSO frame over SCM_RIGHTS-attached shared-memory ring
        w.send_blocking(
            &NicFrame::new_gso_tcp(expected_gso.clone(), 1440, true),
            Some(Duration::from_secs(5)),
        )
        .expect("warden send 64k GSO");

        // Receive 64 KiB GRO + control + dedicated-ingress replies
        let rx0 = w
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("recv gro");
        let rx1 = w
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("recv ctrl");
        let rx2 = w
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("recv ingress");

        assert_eq!(rx0.payload, expected_gso);
        assert!(rx0.header.flags.contains(NicFrameFlags::GRO_COALESCED));
        assert!(rx1.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT));
        assert_eq!(rx1.payload, b"exec-pty-frame");
        assert!(rx2.header.flags.contains(NicFrameFlags::DEDICATED_INGRESS));
        assert_eq!(rx2.payload, b"dedicated-ip-frame");
    });

    let (server_stream, _) = listener.accept().expect("accept unix socket");
    let remote_port =
        SharedMemNicPort::send_to_peer_default(&server_stream).expect("send_to_peer_default");
    let switch_cred = remote_port.peer_cred().expect("switch SO_PEERCRED");
    assert_eq!(switch_cred.pid, std::process::id() as i32);

    let got_tx = remote_port
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("switch recv 64k GSO");
    assert_eq!(got_tx.payload, gso_v6_pkt);
    assert!(got_tx.header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert_eq!(got_tx.header.gso_mss, 1440);

    let mut rx0 = NicFrame::new_ip(gso_v6_pkt.clone());
    rx0.header.flags = NicFrameFlags::GRO_COALESCED;
    remote_port
        .send_blocking(&rx0, Some(Duration::from_secs(5)))
        .expect("send gro");
    remote_port
        .send_blocking(
            &NicFrame::new_control(b"exec-pty-frame".to_vec()),
            Some(Duration::from_secs(5)),
        )
        .expect("send ctrl");
    remote_port
        .send_blocking(
            &NicFrame::new_dedicated_ingress(b"dedicated-ip-frame".to_vec()),
            Some(Duration::from_secs(5)),
        )
        .expect("send ingress");

    warden_thread.join().unwrap();

    // --- Part D: Same-worker Switch forwarding preserves 64 KiB GSO over SharedMemNicPort ---
    let cluster = ShmCluster::new();
    let sw = cluster.spawn_switch(1, 1);
    let (ip_a, _port_a, mut warden_a) =
        cluster.register_shm_sandbox(&sw, JobId::new(1, 10), 1, 10, PlacementEpoch(1));
    let (ip_b, _port_b, mut warden_b) =
        cluster.register_shm_sandbox(&sw, JobId::new(1, 11), 1, 10, PlacementEpoch(1));

    let same_worker_gso = build_ipv6_tcp_packet(
        ip_a,
        ip_b,
        40000,
        9000,
        1,
        1,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &payload_64k,
    );
    warden_a
        .tx_send(&NicFrame::new_gso_tcp(same_worker_gso.clone(), 1440, true))
        .expect("warden A send 64k GSO");
    sw.poll_once();

    let mut rx_b = Vec::new();
    assert_eq!(warden_b.rx_recv_batch(&mut rx_b, 8).unwrap(), 1);
    assert_eq!(rx_b[0].payload, same_worker_gso);
    assert!(rx_b[0].header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert!(
        rx_b[0]
            .header
            .flags
            .contains(NicFrameFlags::CSUM_RX_VERIFIED)
    );
    assert_eq!(sw.stats().local_forwarded_frames, 1);
    assert_eq!(sw.stats().gso_segments_emitted, 0);
}

// ============================================================================
// 2. Full Two-Switch Live Migration Cutover Over Real `rvisor-ring` SHM NICs
// ============================================================================

#[test]
fn shm_nic_two_switch_live_migration_exact_consumer_idx_zero_drops_zero_dups() {
    let cluster = ShmCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let moving_id = JobId::new(4, 100);
    let peer_id = JobId::new(4, 200);
    let net_id = 77u64;

    let (moving_ip, src_port, mut src_warden) =
        cluster.register_shm_sandbox(&sw1, moving_id, 1, net_id, PlacementEpoch(1));
    let (peer_ip, _peer_port, mut peer_warden) =
        cluster.register_shm_sandbox(&sw2, peer_id, 1, net_id, PlacementEpoch(1));

    let make_pkt = |src: Ipv6Addr, dst: Ipv6Addr, n: u32| -> Vec<u8> {
        let mut body = Vec::with_capacity(64);
        body.extend_from_slice(b"MOVE");
        body.extend_from_slice(&n.to_be_bytes());
        body.extend_from_slice(&[0xA5u8; 56]);
        build_ipv6_udp_packet(src, dst, 31000, 41000, &body)
    };
    let extract_id = |frame: &NicFrame| -> u32 {
        let parsed = parse_ip_packet(&frame.payload).expect("parse ipv6 udp");
        let TransportMeta::Udp {
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected UDP");
        };
        let body = &frame.payload[payload_offset..payload_offset + payload_len];
        assert_eq!(&body[..4], b"MOVE");
        u32::from_be_bytes(body[4..8].try_into().unwrap())
    };

    // Warmup traffic across ring wrap-around so byte cursors are non-zero before migration.
    for w in 0u32..40 {
        let warmup_pkt = build_ipv6_udp_packet(peer_ip, moving_ip, 31000, 41000, &[0x11u8; 1400]);
        peer_warden
            .tx_send(&NicFrame::new_ip(warmup_pkt))
            .expect("send warmup");
        if (w + 1) % 8 == 0 {
            pump_switches(&[&sw2, &sw1], 10);
            let mut sink = Vec::new();
            src_warden.rx_recv_batch(&mut sink, 16).unwrap();
        }
    }
    pump_switches(&[&sw2, &sw1], 15);
    let mut drain_warm = Vec::new();
    src_warden.rx_recv_batch(&mut drain_warm, 64).unwrap();
    assert_eq!(src_warden.rx_consumer_idx(), src_port.rx_producer_idx());
    assert!(src_warden.rx_consumer_idx() > 50_000);

    // Step 1: Peer on Switch 2 sends burst 0..32 over UDP tunnel to moving sandbox on Switch 1.
    const BURST: u32 = 32;
    const CONSUME_ON_SRC: usize = 11;
    for n in 0..BURST {
        peer_warden
            .tx_send(&NicFrame::new_ip(make_pkt(peer_ip, moving_ip, n)))
            .expect("peer send burst");
    }
    pump_switches(&[&sw2, &sw1], 30);

    // Step 2: Source warden consumes ONLY first K = 11 frames [0..11], then freezes at exact
    // monotonic byte offset `rx_consumer_idx()`!
    let mut src_frames = Vec::new();
    assert_eq!(
        src_warden
            .rx_recv_batch(&mut src_frames, CONSUME_ON_SRC)
            .unwrap(),
        CONSUME_ON_SRC
    );
    let mut delivered_ids: Vec<u32> = src_frames.iter().map(extract_id).collect();
    assert_eq!(
        delivered_ids,
        (0..CONSUME_ON_SRC as u32).collect::<Vec<_>>()
    );

    let frozen_consumer_idx = src_warden.rx_consumer_idx();
    assert_eq!(frozen_consumer_idx % 8, 0);
    assert!(frozen_consumer_idx < src_port.rx_producer_idx());

    // Step 3: Switch 2 prepares move-in at PlacementEpoch(2).
    sw2.prepare_move_in(
        moving_id,
        PlacementEpoch(2),
        net_id,
        0,
        MeshSet::EMPTY,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare move in");

    // Step 4: Switch 1 begins move-out from `frozen_consumer_idx`, draining ONLY frames [11..32]
    // via `SharedMemNicPort::drain_rx_from` -> `RingProducer::drain_unconsumed_from`.
    let move_out = sw1
        .begin_move_out(
            moving_id,
            frozen_consumer_idx,
            sw2.worker_id(),
            sw2.local_tunnel_addr(),
            sw2.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin move out");
    assert_eq!(move_out.drained_frames, (BURST as usize) - CONSUME_ON_SRC);

    // Repeated drain_rx_from must yield 0 frames (idempotent, zero double-delivery).
    assert!(src_port.drain_rx_from(frozen_consumer_idx).is_empty());

    pump_switches(&[&sw2], 20);
    assert_eq!(
        sw2.stats().move_in_buffered_frames,
        (BURST as u64) - (CONSUME_ON_SRC as u64)
    );

    // Step 5: Send stragglers [32, 33, 34] while Switch 2's location cache still points to Switch 1!
    // Switch 1 forwards stragglers to Switch 2 (epoch 2) and emits `Moved` back to Switch 2.
    for n in 32u32..35 {
        peer_warden
            .tx_send(&NicFrame::new_ip(make_pkt(peer_ip, moving_ip, n)))
            .expect("peer send straggler");
    }
    pump_switches(&[&sw2, &sw1, &sw2], 25);
    assert_eq!(sw1.stats().move_out_stragglers_forwarded, 3);
    assert_eq!(sw2.stats().move_in_buffered_frames, 24); // 21 drained + 3 stragglers

    // Step 6: Target warden attaches on Switch 2 with a fresh SharedMemNicPort + WardenShmNicHandle.
    let (dst_port, mut dst_warden) = SharedMemNicPort::pair().expect("create dst shm nic");
    let move_in = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: moving_id,
            tenant_id: 1,
            network_id: net_id,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: Some(ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach moved sandbox");
    assert_eq!(move_in.sandbox_ipv6, moving_ip);
    assert_eq!(move_in.delivered_buffered_frames, 24);

    // Step 7: Post-move traffic [35..40] arrives directly on Switch 2.
    for n in 35u32..40 {
        peer_warden
            .tx_send(&NicFrame::new_ip(make_pkt(peer_ip, moving_ip, n)))
            .expect("peer send post-move");
    }
    pump_switches(&[&sw2], 15);

    let mut dst_frames = Vec::new();
    assert_eq!(dst_warden.rx_recv_batch(&mut dst_frames, 64).unwrap(), 29);
    let dst_ids: Vec<u32> = dst_frames.iter().map(extract_id).collect();
    assert_eq!(dst_ids, (CONSUME_ON_SRC as u32..40).collect::<Vec<_>>());

    // Combine source + target -> exact 0..40 with ZERO drops and ZERO duplicates!
    delivered_ids.extend(dst_ids);
    assert_eq!(delivered_ids, (0u32..40).collect::<Vec<_>>());

    // Step 8: Bidirectional reply from moved sandbox back to peer succeeds seamlessly.
    dst_warden
        .tx_send(&NicFrame::new_ip(make_pkt(moving_ip, peer_ip, 999)))
        .expect("dst reply");
    pump_switches(&[&sw2], 10);
    let reply = peer_warden.try_recv().expect("peer recv reply");
    assert_eq!(extract_id(&reply), 999);
}

// ============================================================================
// 3. Blue-Green Warden Upgrade Standby Attach (Rollback + Commit, Hazard S:D11.1)
// ============================================================================

#[test]
fn warden_rx_cursor_error_leaves_both_rings_usable() {
    use std::os::unix::fs::FileExt;

    let (port, warden) = SharedMemNicPort::pair().unwrap();
    let standby = WardenShmNicHandle::attach_standby(
        warden.try_clone_handover_fds().unwrap(),
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    let retry_fds = warden.try_clone_handover_fds().unwrap();
    let rx_ring = std::fs::File::from(retry_fds.rx_shm_fd.try_clone().unwrap());
    warden.detach_for_handover();
    assert!(!port.is_closed());

    let head = rvisor_ring::HEADER_OFF_HEAD as u64;
    rx_ring.write_all_at(&1u64.to_ne_bytes(), head).unwrap();
    let err = standby.commit().expect_err("invalid RX head must fail");
    assert!(matches!(
        err,
        ShmNicError::Ring(RingError::Corrupted(
            "standby commit observed unaligned ring head or tail"
        ))
    ));
    assert!(!port.is_closed(), "failed warden commit closed a ring");

    rx_ring.write_all_at(&0u64.to_ne_bytes(), head).unwrap();
    let mut retry = WardenShmNicHandle::attach_standby(retry_fds, DEFAULT_SPIN_ITERS)
        .unwrap()
        .commit()
        .unwrap();
    retry.tx_send(&NicFrame::new_ip(b"tx".to_vec())).unwrap();
    let mut frames = Vec::new();
    assert_eq!(port.tx_dequeue_batch(&mut frames, 1), 1);
    assert_eq!(frames[0].payload, b"tx");
    port.rx_enqueue(NicFrame::new_ip(b"rx".to_vec())).unwrap();
    assert_eq!(retry.try_recv().unwrap().payload, b"rx");
}

#[test]
fn shm_nic_blue_green_warden_standby_rollback_and_commit() {
    let (port, mut old_warden) = SharedMemNicPort::pair().expect("create shm nic");

    // Exchange initial bidirectional traffic so head/tail are non-zero, leaving unread RX frames.
    for i in 0u32..5 {
        port.rx_enqueue(NicFrame::new_ip(format!("rx-{i}").into_bytes()))
            .expect("rx enqueue");
    }
    for i in 0u32..3 {
        old_warden
            .tx_send(&NicFrame::new_ip(format!("tx-{i}").into_bytes()))
            .expect("tx send");
    }
    // Warden consumes rx-0, rx-1, rx-2 (leaving rx-3, rx-4 in flight).
    for i in 0u32..3 {
        let f = old_warden.try_recv().expect("old recv");
        assert_eq!(f.payload, format!("rx-{i}").as_bytes());
    }
    // Switch consumes tx-0, tx-1 (leaving tx-2 in flight).
    let mut tx_got = Vec::new();
    assert_eq!(port.tx_dequeue_batch(&mut tx_got, 2), 2);
    assert_eq!(tx_got[0].payload, b"tx-0");
    assert_eq!(tx_got[1].payload, b"tx-1");

    let rx_prod_before = port.rx_producer_idx();
    let rx_cons_before = old_warden.rx_consumer_idx();
    let tx_prod_before = old_warden.tx_producer_idx();

    // --- Part A: Standby #1 attaches and rolls back (dropped WITHOUT commit) ---
    let fds1 = old_warden
        .try_clone_handover_fds()
        .expect("clone handover fds 1");
    let standby1 =
        WardenShmNicHandle::attach_standby(fds1, DEFAULT_SPIN_ITERS).expect("attach standby 1");
    assert_eq!(standby1.rx_capacity(), SHM_NIC_DEFAULT_CAPACITY);
    assert_eq!(standby1.tx_capacity(), SHM_NIC_DEFAULT_CAPACITY);
    drop(standby1);

    // Active rings MUST remain open and cursors completely untouched!
    assert!(!port.is_closed());
    assert!(!old_warden.is_closed());
    assert_eq!(port.rx_producer_idx(), rx_prod_before);
    assert_eq!(old_warden.rx_consumer_idx(), rx_cons_before);
    assert_eq!(old_warden.tx_producer_idx(), tx_prod_before);

    // Old warden resumes seamlessly: consumes rx-3 and sends tx-3.
    let f3 = old_warden.try_recv().expect("old recv rx-3 after rollback");
    assert_eq!(f3.payload, b"rx-3");
    old_warden
        .tx_send(&NicFrame::new_ip(b"tx-3".to_vec()))
        .expect("old send tx-3 after rollback");

    // --- Part B: Standby #2 attaches over Unix socket SCM_RIGHTS, old warden retires, commit! ---
    let tmp = TempDirGuard::new("standby-handover");
    let handover_sock = tmp.path().join("handover.sock");
    let listener = UnixListener::bind(&handover_sock).expect("bind handover sock");

    let sock_clone = handover_sock.clone();
    let standby_attach = thread::spawn(move || {
        let client = UnixStream::connect(&sock_clone).expect("connect handover sock");
        WardenShmNicHandle::attach_standby_from_peer(&client, DEFAULT_SPIN_ITERS)
            .expect("attach standby from peer")
    });

    let (server, _) = listener.accept().expect("accept handover sock");
    old_warden
        .send_handover_to_standby(&server)
        .expect("send handover to standby");
    let standby2 = standby_attach.join().unwrap();
    assert_eq!(
        standby2.peer_cred().expect("standby peer_cred").pid,
        std::process::id() as i32
    );

    // Switch pushes rx-5 BEFORE handover commit (while rx-4 is still unread).
    port.rx_enqueue(NicFrame::new_ip(b"rx-5".to_vec()))
        .expect("switch push rx-5");

    // Retire old warden cleanly WITHOUT setting STATE_CLOSED, then commit standby #2.
    old_warden.detach_for_handover();
    assert!(
        !port.is_closed(),
        "detach_for_handover must NOT close switch rings"
    );

    let mut new_warden = standby2.commit().expect("commit standby 2");
    assert!(!port.is_closed());
    assert!(!new_warden.is_closed());

    // New warden immediately receives unread rx-4, rx-5, plus newly pushed rx-6 in exact order!
    port.rx_enqueue(NicFrame::new_ip(b"rx-6".to_vec()))
        .expect("switch push rx-6");
    let mut post_rx = Vec::new();
    assert_eq!(new_warden.rx_recv_batch(&mut post_rx, 8).unwrap(), 3);
    assert_eq!(post_rx[0].payload, b"rx-4");
    assert_eq!(post_rx[1].payload, b"rx-5");
    assert_eq!(post_rx[2].payload, b"rx-6");

    // New warden sends tx-4, tx-5 -> switch receives tx-2, tx-3 (old) + tx-4, tx-5 (new)!
    new_warden
        .tx_send(&NicFrame::new_ip(b"tx-4".to_vec()))
        .expect("new send tx-4");
    new_warden
        .tx_send(&NicFrame::new_ip(b"tx-5".to_vec()))
        .expect("new send tx-5");

    tx_got.clear();
    assert_eq!(port.tx_dequeue_batch(&mut tx_got, 8), 4);
    let tx_payloads: Vec<&[u8]> = tx_got.iter().map(|f| f.payload.as_slice()).collect();
    assert_eq!(
        tx_payloads,
        vec![&b"tx-2"[..], &b"tx-3"[..], &b"tx-4"[..], &b"tx-5"[..]]
    );
}

// ============================================================================
// 4. Backpressure, Multi-MiB Ring Wrap-Around & `eventfd` Blocking Wakeup
// ============================================================================

#[test]
fn shm_nic_backpressure_wraparound_multi_mib_and_eventfd_wakeup() {
    // --- Part A: Backpressure on 512 KiB ring with 64 KiB GSO frames ---
    let cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port, mut warden) = SharedMemNicPort::pair_with_ring_config(cfg).expect("create pair");

    // Distinct valid wakeup fds on both ends
    assert!(port.rx_wake_raw_fd() >= 0);
    assert!(port.tx_wake_raw_fd() >= 0);
    assert!(warden.rx_wake_raw_fd() >= 0);
    assert!(warden.tx_wake_raw_fd() >= 0);
    assert_ne!(port.rx_wake_raw_fd(), port.tx_wake_raw_fd());
    assert_ne!(warden.rx_wake_raw_fd(), warden.tx_wake_raw_fd());

    let big = NicFrame::new_gso_tcp(vec![0x7Eu8; 65_536], 1440, true);
    let mut pushed_until_full = 0usize;
    loop {
        match port.try_send(&big) {
            Ok(_) => pushed_until_full += 1,
            Err(err) => {
                assert!(err.is_would_block(), "expected RingError::Full, got {err}");
                break;
            }
        }
    }
    // Each frame is 8 (ring hdr) + 32 (VirtNicFrameHeader) + 65,536 = 65,576 B -> 7 fit in 524,288 B.
    assert_eq!(pushed_until_full, 7);
    assert!(matches!(
        port.rx_enqueue(big.clone()),
        Err(NicError::RingFull)
    ));
    assert_eq!(port.rx_enqueue_batch(std::slice::from_ref(&big)), 0);

    // Popping 1 frame relieves backpressure immediately.
    let one = warden.try_recv().expect("pop 1 big frame");
    assert_eq!(one.payload.len(), 65_536);
    port.try_send(&big).expect("push succeeds after pop");

    // Drain remaining 7 frames cleanly.
    for _ in 0..7 {
        assert_eq!(warden.try_recv().unwrap().payload.len(), 65_536);
    }

    // --- Part B: Concurrent bidirectional multi-MiB streaming across 512 KiB ring wrap-around ---
    let (port_s, warden_s) = SharedMemNicPort::pair().expect("create streaming pair");
    let port_s = Arc::new(port_s);
    let (mut w_tx, mut w_rx, _fd_sock) = warden_s.split();

    const STREAM_FRAMES: u32 = 600; // ~12 MiB per direction (~24x wrap-around of 512 KiB ring!)
    fn size_for(i: u32) -> usize {
        match i % 4 {
            0 => 64,
            1 => 1_500,
            2 => 16_384,
            _ => 65_596, // full 64 KiB TCP GSO + 60 B IPv6/TCP header!
        }
    }
    fn build_tagged(dir: u8, i: u32) -> NicFrame {
        let len = size_for(i);
        let mut payload = vec![0u8; len];
        payload[0] = dir;
        payload[1..5].copy_from_slice(&i.to_le_bytes());
        let seed = (i as u8).wrapping_mul(31).wrapping_add(dir);
        for (idx, b) in payload[5..len - 8].iter_mut().enumerate() {
            *b = seed.wrapping_add((idx as u8).wrapping_mul(13));
        }
        let checksum = fnv1a64(&payload[..len - 8]);
        payload[len - 8..].copy_from_slice(&checksum.to_le_bytes());
        if len > 16_384 {
            NicFrame::new_gso_tcp(payload, 1440, true)
        } else {
            NicFrame::new_ip(payload)
        }
    }
    fn verify_tagged(dir: u8, expected_i: u32, frame: &NicFrame) {
        let expected_len = size_for(expected_i);
        assert_eq!(frame.payload.len(), expected_len);
        assert_eq!(frame.payload[0], dir);
        let got_i = u32::from_le_bytes(frame.payload[1..5].try_into().unwrap());
        assert_eq!(got_i, expected_i);
        let want_csum = fnv1a64(&frame.payload[..expected_len - 8]);
        let got_csum = u64::from_le_bytes(frame.payload[expected_len - 8..].try_into().unwrap());
        assert_eq!(
            got_csum, want_csum,
            "checksum mismatch at frame {expected_i}"
        );
    }

    let t_w_tx = thread::spawn(move || {
        let mut total_bytes = 0usize;
        for i in 0..STREAM_FRAMES {
            let f = build_tagged(1, i);
            total_bytes += f.payload.len();
            w_tx.send_blocking(&f, Some(Duration::from_secs(10)))
                .expect("warden tx send_blocking");
        }
        total_bytes
    });

    let t_w_rx = thread::spawn(move || {
        let mut total_bytes = 0usize;
        for i in 0..STREAM_FRAMES {
            let f = w_rx
                .recv_blocking(Some(Duration::from_secs(10)))
                .expect("warden rx recv_blocking");
            verify_tagged(2, i, &f);
            total_bytes += f.payload.len();
        }
        (total_bytes, w_rx.rx_consumer_idx())
    });

    let port_rx_sender = Arc::clone(&port_s);
    let t_s_rx = thread::spawn(move || {
        for i in 0..STREAM_FRAMES {
            let f = build_tagged(2, i);
            port_rx_sender
                .send_blocking(&f, Some(Duration::from_secs(10)))
                .expect("switch rx send_blocking");
        }
    });

    let mut switch_got_tx_bytes = 0usize;
    for i in 0..STREAM_FRAMES {
        let f = port_s
            .recv_blocking(Some(Duration::from_secs(10)))
            .expect("switch tx recv_blocking");
        verify_tagged(1, i, &f);
        switch_got_tx_bytes += f.payload.len();
    }

    let warden_tx_bytes = t_w_tx.join().unwrap();
    t_s_rx.join().unwrap();
    let (warden_rx_bytes, final_consumer_idx) = t_w_rx.join().unwrap();

    assert_eq!(switch_got_tx_bytes, warden_tx_bytes);
    assert!(warden_tx_bytes > 10 * 1024 * 1024, "must exceed 10 MiB");
    assert!(warden_rx_bytes > 10 * 1024 * 1024, "must exceed 10 MiB");
    assert_eq!(final_consumer_idx, port_s.rx_producer_idx());

    // --- Part C: Eventfd blocking wakeup latency + timeout + arm/disarm ---
    let wake_cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (wake_port, mut wake_warden) =
        SharedMemNicPort::pair_with_ring_config(wake_cfg).expect("create wake pair");

    // Timeout when empty
    let to_err = wake_warden
        .recv_blocking(Some(Duration::from_millis(15)))
        .expect_err("expected timeout");
    assert!(to_err.is_timed_out());

    // Arm / disarm external epoll/poll wakeup API
    assert!(wake_warden.arm_rx_wakeup().unwrap());
    wake_warden.disarm_rx_wakeup().unwrap();
    assert!(wake_port.arm_tx_wakeup().unwrap());
    wake_port.disarm_tx_wakeup().unwrap();

    // Sleeping consumer woken via kernel eventfd (spin_iters == 0)
    let wake_port = Arc::new(wake_port);
    let (tx_ts, rx_ts) = std::sync::mpsc::channel();
    let receiver = thread::spawn(move || {
        let f = wake_warden
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("eventfd wake recv");
        let woken_at = Instant::now();
        tx_ts.send((f, woken_at)).unwrap();
        wake_warden
    });

    // Give receiver plenty of time to enter kernel `poll(2)` on its eventfd.
    thread::sleep(Duration::from_millis(15));
    let sent_at = Instant::now();
    wake_port
        .try_send(&NicFrame::new_ip(b"wake-now".to_vec()))
        .expect("wake send");

    let (woken_frame, woken_at) = rx_ts.recv_timeout(Duration::from_secs(5)).unwrap();
    let wake_latency = woken_at.saturating_duration_since(sent_at);
    assert_eq!(woken_frame.payload, b"wake-now");
    assert!(
        wake_latency < Duration::from_millis(50),
        "eventfd wakeup latency unexpectedly high: {wake_latency:?}"
    );
    let _wake_warden = receiver.join().unwrap();

    // Backpressure eventfd wakeup on send_blocking (TX direction):
    let small_cfg = RingConfig::new(4096, 1024).unwrap().with_spin_iters(0);
    let (bp_port, mut bp_warden) =
        SharedMemNicPort::pair_with_ring_config(small_cfg).expect("create small bp pair");
    let bp_port = Arc::new(bp_port);
    let chunk = NicFrame::new_ip(vec![0xBBu8; 900]);
    while bp_warden.tx_send(&chunk).is_ok() {}

    let bp_sender = thread::spawn(move || {
        bp_warden
            .send_blocking(
                &NicFrame::new_ip(b"after-bp".to_vec()),
                Some(Duration::from_secs(5)),
            )
            .expect("send_blocking wakes when switch drains");
        bp_warden
    });

    thread::sleep(Duration::from_millis(15));
    let mut drained = Vec::new();
    let mut saw_after_bp = false;
    for _ in 0..50 {
        drained.clear();
        if bp_port.tx_dequeue_batch(&mut drained, 16) > 0 {
            if drained.iter().any(|f| f.payload == b"after-bp") {
                saw_after_bp = true;
                break;
            }
        } else {
            thread::sleep(Duration::from_millis(2));
        }
    }
    let _bp_warden = bp_sender.join().unwrap();
    if !saw_after_bp {
        drained.clear();
        bp_port.tx_dequeue_batch(&mut drained, 16);
        saw_after_bp = drained.iter().any(|f| f.payload == b"after-bp");
    }
    assert!(saw_after_bp, "blocked TX producer must wake via eventfd");
}

// ============================================================================
// 5. Malformed / Oversized Frame Rejection & Safe Error Handling
// ============================================================================

#[test]
fn shm_nic_malformed_oversized_and_corrupted_frame_rejection() {
    // Invalid ring configs rejected cleanly.
    let too_small_msg = RingConfig::new(4096, 16).unwrap();
    assert!(matches!(
        SharedMemNicPort::pair_with_ring_config(too_small_msg),
        Err(ShmNicError::InvalidConfig(_))
    ));

    // Oversized payload > MAX_NIC_PAYLOAD_LEN rejected on every entry point.
    let (port, mut warden) = SharedMemNicPort::pair().expect("create shm nic");
    let oversized = NicFrame::new_ip(vec![0xEEu8; MAX_NIC_PAYLOAD_LEN + 1]);
    assert!(matches!(
        warden.tx_send(&oversized),
        Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(_)))
    ));
    assert!(matches!(
        port.try_send(&oversized),
        Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(_)))
    ));
    assert!(matches!(
        port.send_blocking(&oversized, Some(Duration::from_millis(10))),
        Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(_)))
    ));
    assert!(matches!(
        port.rx_enqueue(oversized.clone()),
        Err(NicError::PayloadTooLarge(_))
    ));
    assert_eq!(port.rx_enqueue_batch(&[oversized]), 0);
    assert!(port.stats().rx_dropped_frames >= 4);

    // Payload exceeding custom smaller ring max_msg_len rejected with MessageTooLarge.
    let small_cfg = RingConfig::new(4096, 512).unwrap();
    let (small_port, mut small_warden) =
        SharedMemNicPort::pair_with_ring_config(small_cfg).expect("small ring");
    let medium = NicFrame::new_ip(vec![0x12u8; 600]);
    assert!(matches!(
        small_warden.tx_send(&medium),
        Err(ShmNicError::Ring(RingError::MessageTooLarge { .. }))
    ));
    assert!(matches!(
        small_port.try_send(&medium),
        Err(ShmNicError::Ring(RingError::MessageTooLarge { .. }))
    ));

    // Unsupported VirtNicFrameHeader version rejected on encode & decode.
    let mut bad_ver_frame = NicFrame::new_ip(b"hello".to_vec());
    bad_ver_frame.header.version = 99;
    assert!(matches!(
        encode_shm_frame(&bad_ver_frame, 0),
        Err(ShmNicError::InvalidFrame(NicError::UnsupportedVersion(99)))
    ));

    // Raw malformed wire messages pushed by an untrusted peer over RingEndpoint.
    let pair_cfg = RingPairConfig::symmetric(default_shm_nic_ring_config());
    let (switch_ep, mut raw_warden) = RingPair::create(pair_cfg).expect("raw ring pair");
    let raw_port = SharedMemNicPort::from_endpoint(switch_ep);

    // 1. Empty message
    raw_warden.try_send(&[]).unwrap();
    assert!(raw_port.try_recv().is_err());

    // 2. Truncated magic-only header (4 bytes)
    raw_warden.try_send(b"RVNC").unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::InvalidFrame(NicError::BufferTooShort { .. }))
    ));

    // 3. Invalid magic
    raw_warden
        .try_send(&[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0])
        .unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::InvalidFrame(NicError::InvalidMagic(_)))
    ));

    // 4. VirtNicFrameHeader with truncated payload
    let mut trunc = encode_shm_frame(&NicFrame::new_ip(vec![0x11u8; 32]), 0).unwrap();
    trunc.truncate(VirtNicFrameHeader::WIRE_LEN + 10);
    raw_warden.try_send(&trunc).unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::InvalidFrame(NicError::BufferTooShort { .. }))
    ));

    // 5. VirtNicFrameHeader with trailing garbage bytes
    let mut trailing = encode_shm_frame(&NicFrame::new_ip(b"exact".to_vec()), 0).unwrap();
    trailing.extend_from_slice(b"EXTRA");
    raw_warden.try_send(&trailing).unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::Ring(RingError::Protocol(_)))
    ));

    // 6. VirtNicFrameHeader v2 with non-zero reserved bytes
    let mut bad_res = encode_shm_frame(&NicFrame::new_ip(b"ok".to_vec()), 0).unwrap();
    bad_res[18] = 1;
    raw_warden.try_send(&bad_res).unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::InvalidFrame(NicError::NonZeroReserved))
    ));

    // 7. Malformed NicFrameMeta (GSO flag without gso_mss)
    let mut bad_meta = [0u8; 20];
    bad_meta[0..2].copy_from_slice(&1u16.to_le_bytes()); // version 1
    bad_meta[2..4].copy_from_slice(&NIC_FLAG_GSO.to_le_bytes()); // GSO flag, gso_mss = 0
    bad_meta[8..12].copy_from_slice(&4u32.to_le_bytes());
    raw_warden.try_send(&bad_meta).unwrap();
    assert!(matches!(
        raw_port.try_recv(),
        Err(ShmNicError::Ring(RingError::Protocol(_)))
    ));

    // Direct decode_shm_frame check on malformed inputs
    assert!(decode_shm_frame(&bad_meta).is_err());
    assert!(decode_shm_frame(&[]).is_err());

    // Batch dequeue safely skips malformed frames without panicking and keeps valid frames!
    let malformed_before = raw_port.stats().malformed_tx_frames;
    assert_eq!(malformed_before, 7);

    let good1 = encode_shm_frame(&NicFrame::new_ip(b"good-1".to_vec()), 10).unwrap();
    let good2 = encode_shm_frame(&NicFrame::new_ip(b"good-2".to_vec()), 11).unwrap();
    raw_warden.try_send(&good1).unwrap();
    raw_warden.try_send(b"GARBAGE_FRAME_1234567890").unwrap();
    raw_warden.try_send(&trailing).unwrap();
    raw_warden.try_send(&good2).unwrap();

    let mut out = Vec::new();
    let got = raw_port.tx_dequeue_batch(&mut out, 8);
    assert_eq!(got, 2);
    assert_eq!(out[0].payload, b"good-1");
    assert_eq!(out[1].payload, b"good-2");
    assert_eq!(raw_port.stats().malformed_tx_frames, malformed_before + 2);

    // Invalid drain_rx_from_checked cursors rejected cleanly without panicking.
    port.rx_enqueue(NicFrame::new_ip(b"f0".to_vec())).unwrap();
    port.rx_enqueue(NicFrame::new_ip(b"f1".to_vec())).unwrap();
    let _ = warden.try_recv().unwrap();
    let valid_idx = warden.rx_consumer_idx();
    // Force producer to observe updated tail.
    port.rx_enqueue(NicFrame::new_ip(b"f2".to_vec())).unwrap();
    let prod = port.rx_producer_idx();

    // Unaligned cursor
    assert!(
        port.drain_rx_from_checked(valid_idx + 1)
            .unwrap_err()
            .is_corrupted()
    );
    // Past producer_idx
    assert!(
        port.drain_rx_from_checked(prod + 8)
            .unwrap_err()
            .is_corrupted()
    );
    // Behind observed consumer tail
    assert!(
        port.drain_rx_from_checked(valid_idx - 8)
            .unwrap_err()
            .is_corrupted()
    );
    // Trait method fails safe without panicking
    assert!(port.drain_rx_from(valid_idx + 1).is_empty());

    // Valid drain still succeeds cleanly!
    let valid_drained = port.drain_rx_from_checked(valid_idx).unwrap();
    assert_eq!(valid_drained.len(), 2);
    assert_eq!(valid_drained[0].payload, b"f1");
    assert_eq!(valid_drained[1].payload, b"f2");

    // Peer close propagation after draining remaining frames.
    port.rx_enqueue(NicFrame::new_ip(b"final-frame".to_vec()))
        .unwrap();
    port.close();
    assert!(port.is_closed());
    assert!(warden.is_closed());
    // Must still drain f1, f2, final-frame before reporting Closed!
    let mut tail_frames = Vec::new();
    assert_eq!(warden.rx_recv_batch(&mut tail_frames, 8).unwrap(), 3);
    assert_eq!(tail_frames[2].payload, b"final-frame");
    assert!(warden.try_recv().unwrap_err().is_closed());
    assert!(
        warden
            .rx_recv_batch(&mut tail_frames, 8)
            .unwrap_err()
            .is_closed()
    );
}

// ============================================================================
// 6. True Cross-Process `SCM_RIGHTS` + `SO_PEERCRED` Verification
// ============================================================================

const CROSS_PROC_NIC_SOCK_ENV: &str = "RVISOR_SHM_NIC_CROSS_PROC_SOCK";

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child still owned").id()
    }

    fn wait_success(mut self) {
        let mut child = self.0.take().expect("child still owned");
        let status = child.wait().expect("wait for child process");
        assert!(status.success(), "child process exited with {status}");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn shm_nic_cross_process_helper() {
    let Ok(sock_path) = std::env::var(CROSS_PROC_NIC_SOCK_ENV) else {
        return;
    };

    let stream = UnixStream::connect(&sock_path).expect("child connect to parent socket");
    let mut warden =
        WardenShmNicHandle::attach_from_peer(&stream, 0).expect("child attach_from_peer");

    // Receive full 64 KiB IPv6/TCP GSO frame from parent switch over shared memory + eventfd.
    let rx = warden
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("child recv 64k GSO");
    assert_eq!(rx.payload.len(), 65_536 + 60);
    assert!(rx.header.flags.contains(NicFrameFlags::GSO_TCP_V6));
    assert_eq!(rx.header.gso_mss, 1440);

    // Echo it back to parent switch with GRO flag set.
    let mut reply = NicFrame::new_ip(rx.payload);
    reply.header.flags = NicFrameFlags::GRO_COALESCED;
    warden
        .send_blocking(&reply, Some(Duration::from_secs(5)))
        .expect("child send reply");
}

#[test]
fn shm_nic_cross_process_scm_rights_and_peercred() {
    let tmp = TempDirGuard::new("xproc");
    let sock_path = tmp.path().join("xproc-nic.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind xproc socket");

    let exe = std::env::current_exe().expect("locate current test executable");
    let child = std::process::Command::new(exe)
        .args(["--exact", "shm_nic_cross_process_helper"])
        .env(CROSS_PROC_NIC_SOCK_ENV, &sock_path)
        .spawn()
        .expect("spawn child test process");
    let child_guard = ChildGuard::new(child);
    let child_pid = child_guard.id() as i32;
    assert_ne!(child_pid, std::process::id() as i32);

    let (server_sock, _) = listener.accept().expect("accept child socket");
    let cfg = RingPairConfig::symmetric(default_shm_nic_ring_config().with_spin_iters(0));
    let port = SharedMemNicPort::send_to_peer(&server_sock, cfg).expect("send_to_peer");

    // Kernel SO_PEERCRED MUST report the real distinct child PID!
    let cred = port.peer_cred().expect("SO_PEERCRED");
    assert_eq!(cred.pid, child_pid);

    let payload_64k: Vec<u8> = (0..65_536usize)
        .map(|i| (i.wrapping_mul(19)) as u8)
        .collect();
    let pkt = build_ipv6_tcp_packet(
        Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1),
        Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 2),
        12000,
        8080,
        1,
        1,
        tcp_flags::ACK,
        65535,
        &payload_64k,
    );
    port.send_blocking(
        &NicFrame::new_gso_tcp(pkt.clone(), 1440, true),
        Some(Duration::from_secs(5)),
    )
    .expect("parent send 64k GSO");

    let echoed = port
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("parent recv echoed 64k");
    assert!(echoed.header.flags.contains(NicFrameFlags::GRO_COALESCED));
    assert_eq!(echoed.payload, pkt);

    child_guard.wait_success();
}

// ============================================================================
// 7. Event-Driven `WardenShmNicPump` Integration Tests
// ============================================================================

struct SwitchPollThreadGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SwitchPollThreadGuard {
    fn spawn(sw: Arc<Switch>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if sw.poll_once() == 0 {
                    thread::sleep(Duration::from_micros(50));
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SwitchPollThreadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Echo driver that swaps IPv6 src/dst addresses on incoming packets and queues them on TX
/// (preserving `NIC_FLAG_GSO` and `gso_mss`) without manually calling any waker, proving the
/// pump flushes TX after `process_rx_batch` on its own.
struct EchoPumpDriver {
    tx_queue: Mutex<VecDeque<(NicFrameMeta, Vec<u8>)>>,
}

impl EchoPumpDriver {
    fn new() -> Self {
        Self {
            tx_queue: Mutex::new(VecDeque::new()),
        }
    }
}

impl WardenNicDriver for EchoPumpDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        let mut q = self.tx_queue.lock().unwrap();
        for &(meta, pkt) in frames {
            // Swap IPv6 source (bytes 8..24) and destination (bytes 24..40) addresses.
            assert!(pkt.len() >= 40, "expected IPv6 packet");
            let mut reply = pkt.to_vec();
            let mut src = [0u8; 16];
            let mut dst = [0u8; 16];
            src.copy_from_slice(&reply[8..24]);
            dst.copy_from_slice(&reply[24..40]);
            reply[8..24].copy_from_slice(&dst);
            reply[24..40].copy_from_slice(&src);

            let mut reply_flags = NIC_FLAG_TX_CSUM;
            if (meta.flags & NIC_FLAG_GSO) != 0 {
                reply_flags |= NIC_FLAG_GSO;
            }
            let reply_meta = NicFrameMeta::new(reply_flags, meta.gso_mss, reply.len() as u32);
            q.push_back((reply_meta, reply));
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut q = self.tx_queue.lock().unwrap();
        let mut sent = 0usize;
        while let Some((meta, pkt)) = q.pop_front() {
            match emit(meta, &pkt) {
                Ok(()) => sent += 1,
                Err(_) => {
                    q.push_front((meta, pkt));
                    break;
                }
            }
        }
        sent
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

/// Client driver whose `enqueue_tx` invokes the installed `tx_waker` (mirroring `NetSubsystem`).
struct ClientPumpDriver {
    tx_queue: Mutex<VecDeque<(NicFrameMeta, Vec<u8>)>>,
    rx_tx: Mutex<mpsc::Sender<(NicFrameMeta, Vec<u8>)>>,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl ClientPumpDriver {
    fn new() -> (Self, mpsc::Receiver<(NicFrameMeta, Vec<u8>)>) {
        let (rx_tx, rx_rx) = mpsc::channel();
        (
            Self {
                tx_queue: Mutex::new(VecDeque::new()),
                rx_tx: Mutex::new(rx_tx),
                waker: Mutex::new(None),
            },
            rx_rx,
        )
    }

    fn set_tx_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.waker.lock().unwrap() = Some(waker);
    }

    fn enqueue_tx(&self, meta: NicFrameMeta, pkt: Vec<u8>) {
        self.tx_queue.lock().unwrap().push_back((meta, pkt));
        if let Some(waker) = self.waker.lock().unwrap().as_ref() {
            waker();
        }
    }
}

impl WardenNicDriver for ClientPumpDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        let sender = self.rx_tx.lock().unwrap();
        for &(meta, pkt) in frames {
            let _ = sender.send((meta, pkt.to_vec()));
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut q = self.tx_queue.lock().unwrap();
        let mut sent = 0usize;
        while let Some((meta, pkt)) = q.pop_front() {
            match emit(meta, &pkt) {
                Ok(()) => sent += 1,
                Err(_) => {
                    q.push_front((meta, pkt));
                    break;
                }
            }
        }
        sent
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

#[test]
fn shm_nic_pump_bidirectional_low_latency_wakeup_ping_pong_and_64k_gso() {
    pump_ping_pong_and_64k_gso(WardenNicPumpConfig::default());
}

/// Same traffic through the TX-thread handoff path (`inline_tx = false`) with the RX spin window on.
#[test]
fn shm_nic_pump_tx_thread_handoff_and_rx_spin_ping_pong_and_64k_gso() {
    pump_ping_pong_and_64k_gso(WardenNicPumpConfig {
        inline_tx: false,
        rx_spin: Duration::from_micros(50),
        ..WardenNicPumpConfig::default()
    });
}

fn pump_ping_pong_and_64k_gso(base_cfg: WardenNicPumpConfig) {
    let cluster = ShmCluster::new();
    let sw = Arc::new(cluster.spawn_switch(1, 1));

    let zero_spin_cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port_a, warden_a) =
        SharedMemNicPort::pair_with_ring_config(zero_spin_cfg).expect("create port A");
    let (port_b, warden_b) =
        SharedMemNicPort::pair_with_ring_config(zero_spin_cfg).expect("create port B");
    let port_a = Arc::new(port_a);
    let port_b = Arc::new(port_b);

    let job_a = JobId::new(9, 1);
    let job_b = JobId::new(9, 2);
    let net_id = 42u64;

    let ip_a = sw
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 1,
            network_id: net_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .expect("register sandbox A");
    let ip_b = sw
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 1,
            network_id: net_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .expect("register sandbox B");

    for (job_id, ep) in [(job_a, PlacementEpoch(1)), (job_b, PlacementEpoch(1))] {
        cluster.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: ep,
            tenant_id: 1,
            environment_id: 0,
            network_id: net_id,
            mesh_ids: MeshSet::EMPTY,
        });
    }

    let _sw_guard = SwitchPollThreadGuard::spawn(Arc::clone(&sw));

    let driver_a = Arc::new(EchoPumpDriver::new());
    let (driver_b_raw, rx_b_chan) = ClientPumpDriver::new();
    let driver_b = Arc::new(driver_b_raw);

    // Long 120 ms `rx_poll_timeout` with `spin_iters = 0`: fast ping-pong proves real kernel
    // `eventfd` RX wakeup and condvar `tx_waker` wakeup rather than polling fallback!
    let pump_cfg = WardenNicPumpConfig {
        rx_batch_size: 32,
        rx_poll_timeout: Duration::from_millis(120),
        default_timer_interval: None,
        ..base_cfg
    };

    let mut pump_a = WardenShmNicPump::spawn(
        warden_a,
        Arc::clone(&driver_a) as Arc<dyn WardenNicDriver>,
        pump_cfg,
    )
    .expect("spawn pump A");
    let mut pump_b = WardenShmNicPump::spawn(
        warden_b,
        Arc::clone(&driver_b) as Arc<dyn WardenNicDriver>,
        pump_cfg,
    )
    .expect("spawn pump B");
    driver_b.set_tx_waker(pump_b.tx_waker());

    // Let both pumps park cleanly in kernel poll(2) + Condvar::wait.
    thread::sleep(Duration::from_millis(20));

    // --- Part A: 20 consecutive 64-byte IPv6 UDP ping-pong round-trips ---
    // 40 B IPv6 header + 8 B UDP header + 16 B body = exact 64 B frame!
    const PING_ROUNDS: u32 = 20;
    let ping_start = Instant::now();
    for seq in 0..PING_ROUNDS {
        let mut body = [0u8; 16];
        body[0..4].copy_from_slice(b"PING");
        body[4..8].copy_from_slice(&seq.to_be_bytes());
        body[8..16].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_be_bytes());
        let pkt = build_ipv6_udp_packet(ip_b, ip_a, 40000, 50000, &body);
        assert_eq!(pkt.len(), 64);

        let meta = NicFrameMeta::new(NIC_FLAG_TX_CSUM, 0, pkt.len() as u32);
        driver_b.enqueue_tx(meta, pkt.clone());

        let (reply_meta, reply_pkt) = rx_b_chan
            .recv_timeout(Duration::from_secs(5))
            .expect("receive 64 B pong");
        assert_eq!(reply_pkt.len(), 64);
        assert_eq!(reply_meta.payload_len, 64);
        assert_eq!(&reply_pkt[48..64], &body);
    }
    let ping_elapsed = ping_start.elapsed();
    // 20 rounds * 2 hops at 120 ms polling would take ~4.8 s; eventfd + tx_waker takes a few ms!
    assert!(
        ping_elapsed < Duration::from_millis(1_000),
        "20 ping-pong rounds unexpectedly slow (eventfd/tx_waker wakeup stalled?): {ping_elapsed:?}"
    );

    // --- Part B: Full 64 KiB GSO frames (both 65,536 B NicFrameMeta & 65,596 B TCP GSO) ---
    thread::sleep(Duration::from_millis(15));

    // B1: Exact 65,536 B (`NIC_MAX_GSO_PAYLOAD_LEN`) GSO frame over `NicFrameMeta` wire format.
    let body_64k_meta: Vec<u8> = (0..(NIC_MAX_GSO_PAYLOAD_LEN as usize - 60))
        .map(|i| (i.wrapping_mul(29) ^ 0x5A) as u8)
        .collect();
    let gso_65536 = build_ipv6_tcp_packet(
        ip_b,
        ip_a,
        42000,
        8080,
        100,
        200,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &body_64k_meta,
    );
    assert_eq!(gso_65536.len(), NIC_MAX_GSO_PAYLOAD_LEN as usize);
    let gso_meta_1 = NicFrameMeta::new(
        NIC_FLAG_TX_CSUM | NIC_FLAG_GSO,
        1440,
        gso_65536.len() as u32,
    );
    let gso_t0 = Instant::now();
    driver_b.enqueue_tx(gso_meta_1, gso_65536.clone());
    let (got_meta_1, got_pkt_1) = rx_b_chan
        .recv_timeout(Duration::from_secs(5))
        .expect("receive 65,536 B GSO echo");
    assert!(
        gso_t0.elapsed() < Duration::from_millis(100),
        "64 KiB GSO wakeup latency unexpectedly high: {:?}",
        gso_t0.elapsed()
    );
    assert_eq!(got_pkt_1.len(), gso_65536.len());
    assert_eq!(&got_pkt_1[40..], &gso_65536[40..]);
    assert_ne!(got_meta_1.flags & NIC_FLAG_GSO, 0);
    assert_eq!(got_meta_1.gso_mss, 1440);

    // B2: Full 65,536 B TCP payload + 60 B IPv6/TCP header = 65,596 B GSO super-packet!
    let body_64k_full: Vec<u8> = (0..65_536usize)
        .map(|i| (i.wrapping_mul(41) ^ (i >> 6)) as u8)
        .collect();
    let gso_65596 = build_ipv6_tcp_packet(
        ip_b,
        ip_a,
        42001,
        8081,
        300,
        400,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &body_64k_full,
    );
    assert_eq!(gso_65596.len(), 65_596);
    let gso_meta_2 = NicFrameMeta::new(
        NIC_FLAG_TX_CSUM | NIC_FLAG_GSO,
        1440,
        gso_65596.len() as u32,
    );
    driver_b.enqueue_tx(gso_meta_2, gso_65596.clone());
    let (got_meta_2, got_pkt_2) = rx_b_chan
        .recv_timeout(Duration::from_secs(5))
        .expect("receive 65,596 B GSO echo");
    assert_eq!(got_pkt_2.len(), 65_596);
    assert_eq!(&got_pkt_2[40..], &gso_65596[40..]);
    assert_ne!(got_meta_2.flags & NIC_FLAG_GSO, 0);
    assert_eq!(got_meta_2.gso_mss, 1440);
    assert_eq!(sw.stats().gso_segments_emitted, 0);

    // Verify exact stats and RX cursors on both pumps. Wait briefly for the
    // background TX threads to finish publishing `tx_frames`/`tx_bytes` after
    // the last frame was popped from the shared ring (important on weakly
    // ordered multi-core systems such as arm64).
    let expected_frames = u64::from(PING_ROUNDS) + 2;
    let expected_bytes = u64::from(PING_ROUNDS) * 64 + 65_536 + 65_596;
    let wait_for_stats = |pump: &WardenShmNicPump,
                          pred: &dyn Fn(&WardenNicPumpStats) -> bool|
     -> WardenNicPumpStats {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let s = pump.stats();
            if pred(&s) || Instant::now() >= deadline {
                return s;
            }
            thread::yield_now();
        }
    };
    let stats_a = wait_for_stats(&pump_a, &|s| {
        s.rx_frames == expected_frames
            && s.tx_frames == expected_frames
            && s.tx_bytes == expected_bytes
    });
    let stats_b = wait_for_stats(&pump_b, &|s| {
        s.rx_frames == expected_frames
            && s.tx_frames == expected_frames
            && s.tx_bytes == expected_bytes
    });
    assert_eq!(stats_a.rx_frames, expected_frames);
    assert_eq!(stats_a.rx_bytes, expected_bytes);
    assert_eq!(stats_a.tx_frames, expected_frames);
    assert_eq!(stats_a.tx_bytes, expected_bytes);
    assert_eq!(stats_a.timer_polls, 0);
    // Inline TX: replies leave on the RX / waker thread, so the TX thread is rarely woken.
    let tx_thread_woken_per_frame = |wakeups: u64| {
        if pump_cfg.inline_tx {
            wakeups < expected_frames
        } else {
            wakeups >= expected_frames
        }
    };
    assert!(tx_thread_woken_per_frame(stats_a.tx_wakeups));

    assert_eq!(stats_b.rx_frames, expected_frames);
    assert_eq!(stats_b.rx_bytes, expected_bytes);
    assert_eq!(stats_b.tx_frames, expected_frames);
    assert_eq!(stats_b.tx_bytes, expected_bytes);
    assert_eq!(stats_b.timer_polls, 0);
    assert!(tx_thread_woken_per_frame(stats_b.tx_wakeups));

    assert_eq!(pump_a.rx_consumer_idx(), port_a.rx_producer_idx());
    assert_eq!(pump_b.rx_consumer_idx(), port_b.rx_producer_idx());

    // Close switch ports so RX threads wake immediately via eventfd, then shut down cleanly.
    port_a.close();
    port_b.close();
    pump_a.shutdown();
    pump_a.shutdown(); // idempotent
    pump_b.shutdown();
    assert!(!pump_a.is_running());
    assert!(!pump_b.is_running());

    // --- Part C: TX RingFull backpressure recovery on a tight 4 KiB ring ---
    let tight_cfg = RingConfig::new(4096, 1024).unwrap().with_spin_iters(0);
    let (bp_port, bp_warden) =
        SharedMemNicPort::pair_with_ring_config(tight_cfg).expect("create tight ring pair");
    let (bp_driver_raw, _bp_rx) = ClientPumpDriver::new();
    let bp_driver = Arc::new(bp_driver_raw);
    let mut bp_pump = WardenShmNicPump::spawn(
        bp_warden,
        Arc::clone(&bp_driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig {
            rx_batch_size: 8,
            rx_poll_timeout: Duration::from_millis(20),
            default_timer_interval: None,
            ..WardenNicPumpConfig::default()
        },
    )
    .expect("spawn backpressure pump");
    bp_driver.set_tx_waker(bp_pump.tx_waker());

    // Queue 12 x 900 B frames (> 2.5x the 4 KiB ring capacity), pause briefly so the TX ring
    // saturates and exercises backpressure retry, then drain all 12 frames cleanly in order.
    const BP_FRAMES: u32 = 12;
    for seq in 0..BP_FRAMES {
        let mut payload = vec![0xABu8; 900];
        payload[0..4].copy_from_slice(&seq.to_be_bytes());
        let meta = NicFrameMeta::new(0, 0, payload.len() as u32);
        bp_driver.enqueue_tx(meta, payload);
    }
    thread::sleep(Duration::from_millis(12));
    for expected_seq in 0..BP_FRAMES {
        let got = bp_port
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("recv backpressured TX frame");
        assert_eq!(got.payload.len(), 900);
        assert_eq!(
            u32::from_be_bytes(got.payload[0..4].try_into().unwrap()),
            expected_seq
        );
    }
    let bp_stats = wait_for_stats(&bp_pump, &|s| {
        s.tx_frames == u64::from(BP_FRAMES) && s.tx_bytes == u64::from(BP_FRAMES) * 900
    });
    assert_eq!(bp_stats.tx_frames, u64::from(BP_FRAMES));
    assert_eq!(bp_stats.tx_bytes, u64::from(BP_FRAMES) * 900);
    bp_port.close();
    bp_pump.shutdown();
    assert_eq!(bp_pump.stats().tx_frames, u64::from(BP_FRAMES));
    assert_eq!(bp_pump.stats().tx_bytes, u64::from(BP_FRAMES) * 900);
}

/// Timer-wheel mock driver emitting a TX packet whenever a scheduled deadline expires.
struct TimerWheelPumpDriver {
    deadlines: Mutex<VecDeque<(Instant, Vec<u8>)>>,
    tx_queue: Mutex<VecDeque<(NicFrameMeta, Vec<u8>)>>,
    fired: AtomicUsize,
}

impl TimerWheelPumpDriver {
    fn new() -> Self {
        Self {
            deadlines: Mutex::new(VecDeque::new()),
            tx_queue: Mutex::new(VecDeque::new()),
            fired: AtomicUsize::new(0),
        }
    }

    fn schedule(&self, at: Instant, payload: Vec<u8>) {
        let mut d = self.deadlines.lock().unwrap();
        d.push_back((at, payload));
        d.make_contiguous().sort_by_key(|(t, _)| *t);
    }

    fn fired_count(&self) -> usize {
        self.fired.load(Ordering::Acquire)
    }
}

impl WardenNicDriver for TimerWheelPumpDriver {
    fn process_rx_batch(&self, _frames: &[(NicFrameMeta, &[u8])]) {}

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut q = self.tx_queue.lock().unwrap();
        let mut sent = 0usize;
        while let Some((meta, pkt)) = q.pop_front() {
            match emit(meta, &pkt) {
                Ok(()) => sent += 1,
                Err(_) => {
                    q.push_front((meta, pkt));
                    break;
                }
            }
        }
        sent
    }

    fn poll_timers(&self) {
        let now = Instant::now();
        let mut d = self.deadlines.lock().unwrap();
        let mut tx = self.tx_queue.lock().unwrap();
        while let Some((deadline, _)) = d.front() {
            if *deadline <= now {
                let (_, payload) = d.pop_front().unwrap();
                let meta = NicFrameMeta::new(0, 0, payload.len() as u32);
                tx.push_back((meta, payload));
                self.fired.fetch_add(1, Ordering::Release);
            } else {
                break;
            }
        }
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        let d = self.deadlines.lock().unwrap();
        let (earliest, _) = d.front()?;
        Some(earliest.saturating_duration_since(Instant::now()))
    }
}

#[test]
fn shm_nic_pump_timer_wheel_wakeup_and_immediate_shutdown() {
    let cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port, warden) = SharedMemNicPort::pair_with_ring_config(cfg).expect("create shm pair");
    let driver = Arc::new(TimerWheelPumpDriver::new());

    let pump_cfg = WardenNicPumpConfig {
        rx_batch_size: 16,
        rx_poll_timeout: Duration::from_millis(25),
        default_timer_interval: None,
        ..WardenNicPumpConfig::default()
    };
    let mut pump = WardenShmNicPump::spawn(
        warden,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        pump_cfg,
    )
    .expect("spawn timer pump");

    // Part A: With `next_timer_wait() == None` and `default_timer_interval == None`, the TX/timer
    // thread parks indefinitely with ZERO spurious timer polls.
    thread::sleep(Duration::from_millis(40));
    assert_eq!(pump.stats().timer_polls, 0);
    assert_eq!(driver.fired_count(), 0);

    // Part B: Arm 3 staggered timers (+15 ms, +30 ms, +45 ms) and wake TX once; each expiration
    // must fire `poll_timers` cleanly while idle and flush the generated TX frame immediately.
    let base = Instant::now();
    driver.schedule(base + Duration::from_millis(15), b"rto-0".to_vec());
    driver.schedule(base + Duration::from_millis(30), b"rto-1".to_vec());
    driver.schedule(base + Duration::from_millis(45), b"rto-2".to_vec());
    pump.wake_tx();

    for expected in [
        b"rto-0".as_slice(),
        b"rto-1".as_slice(),
        b"rto-2".as_slice(),
    ] {
        let frame = port
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("receive timer-triggered TX frame");
        assert_eq!(frame.payload.as_slice(), expected);
    }

    assert_eq!(driver.fired_count(), 3);
    // Wait briefly for the background TX thread to finish publishing the final
    // `tx_frames`/`tx_bytes` counters after the ring consumer popped `"rto-2"`.
    let stats_deadline = Instant::now() + Duration::from_secs(2);
    let stats_after_timers = loop {
        let s = pump.stats();
        if (s.tx_frames == 3 && s.tx_bytes == 15) || Instant::now() >= stats_deadline {
            break s;
        }
        thread::yield_now();
    };
    assert!(stats_after_timers.timer_polls >= 3);
    assert_eq!(stats_after_timers.tx_frames, 3);
    assert_eq!(stats_after_timers.tx_bytes, 15);

    // Once all timers finish (`next_timer_wait() == None`), no further idle timer polls occur.
    let polls_when_idle = pump.stats().timer_polls;
    thread::sleep(Duration::from_millis(40));
    assert_eq!(pump.stats().timer_polls, polls_when_idle);

    // Part C: Arm a 60-second timer so TX thread parks in `wait_timeout(60s)`, then verify
    // `shutdown()` wakes and joins both threads immediately (far below 60 seconds).
    driver.schedule(
        Instant::now() + Duration::from_secs(60),
        b"never-fires".to_vec(),
    );
    pump.wake_tx();
    thread::sleep(Duration::from_millis(10));

    port.close();
    let shut_start = Instant::now();
    pump.shutdown();
    let shut_elapsed = shut_start.elapsed();
    assert!(
        shut_elapsed < Duration::from_millis(500),
        "shutdown took unexpectedly long with a 60 s timer armed: {shut_elapsed:?}"
    );
    assert!(!pump.is_running());
    assert_eq!(driver.fired_count(), 3);

    // Idempotent second shutdown is instant.
    pump.shutdown();
}

#[test]
fn shm_nic_pump_earlier_timer_wakes_tx_parked_on_later_deadline() {
    let cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port, warden) = SharedMemNicPort::pair_with_ring_config(cfg).expect("pair");
    let driver = Arc::new(TimerWheelPumpDriver::new());
    let mut pump = WardenShmNicPump::spawn(
        warden,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("spawn");
    driver.schedule(Instant::now() + Duration::from_secs(5), b"late".to_vec());
    pump.wake_tx();
    thread::sleep(Duration::from_millis(30));
    let armed = Instant::now();
    driver.schedule(armed + Duration::from_millis(10), b"early".to_vec());
    pump.wake_tx();
    let frame = port
        .recv_blocking(Some(Duration::from_secs(2)))
        .expect("early timer frame");
    assert_eq!(frame.payload.as_slice(), b"early");
    assert!(
        armed.elapsed() < Duration::from_millis(500),
        "{:?}",
        armed.elapsed()
    );
    pump.shutdown();
}

#[test]
fn shm_nic_pump_pause_on_open_idle_ring_is_prompt_with_default_poll_timeout() {
    let cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port, warden) = SharedMemNicPort::pair_with_ring_config(cfg).expect("pair");
    let driver = Arc::new(TimerWheelPumpDriver::new());
    let mut pump = WardenShmNicPump::spawn(
        warden,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("spawn");
    thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    let _ = pump.pause_for_snapshot();
    let paused = t.elapsed();
    assert!(paused < Duration::from_millis(300), "pause took {paused:?}");
    drop(port);
    pump.shutdown();
}

/// Snapshot test driver that records delivered frame IDs, pauses deterministically at a target
/// count so in-flight RX frames remain queued in shared memory, and supports outbound TX flushing.
struct SnapshotPumpDriver {
    received_ids: Mutex<Vec<u32>>,
    warmup_received: AtomicUsize,
    warmup_done_tx: Mutex<Option<mpsc::Sender<()>>>,
    warmup_target: usize,
    pause_at_stream_count: usize,
    pause_hit_tx: Mutex<Option<mpsc::Sender<()>>>,
    resume_gate: (Mutex<bool>, Condvar),
    tx_queue: Mutex<VecDeque<(NicFrameMeta, Vec<u8>)>>,
}

impl SnapshotPumpDriver {
    fn new(
        warmup_target: usize,
        pause_at_stream_count: usize,
    ) -> (Self, mpsc::Receiver<()>, mpsc::Receiver<()>) {
        let (warmup_tx, warmup_rx) = mpsc::channel();
        let (pause_tx, pause_rx) = mpsc::channel();
        (
            Self {
                received_ids: Mutex::new(Vec::new()),
                warmup_received: AtomicUsize::new(0),
                warmup_done_tx: Mutex::new(Some(warmup_tx)),
                warmup_target,
                pause_at_stream_count,
                pause_hit_tx: Mutex::new(Some(pause_tx)),
                resume_gate: (Mutex::new(false), Condvar::new()),
                tx_queue: Mutex::new(VecDeque::new()),
            },
            warmup_rx,
            pause_rx,
        )
    }

    fn release_gate(&self) {
        let mut released = self.resume_gate.0.lock().unwrap();
        *released = true;
        self.resume_gate.1.notify_all();
    }

    fn enqueue_tx(&self, payload: Vec<u8>) {
        let meta = NicFrameMeta::new(0, 0, payload.len() as u32);
        self.tx_queue.lock().unwrap().push_back((meta, payload));
    }
}

impl WardenNicDriver for SnapshotPumpDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        let mut hit_pause = false;
        let mut throttle = false;
        for &(_meta, payload) in frames {
            if payload.starts_with(b"WARM") {
                let n = self.warmup_received.fetch_add(1, Ordering::AcqRel) + 1;
                if n >= self.warmup_target
                    && let Some(tx) = self.warmup_done_tx.lock().unwrap().take()
                {
                    let _ = tx.send(());
                }
            } else if payload.starts_with(b"SNAP") {
                let id = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                let mut ids = self.received_ids.lock().unwrap();
                ids.push(id);
                if ids.len() >= self.pause_at_stream_count {
                    if let Some(tx) = self.pause_hit_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                        hit_pause = true;
                    } else {
                        throttle = true;
                    }
                }
            }
        }

        if hit_pause {
            let mut released = self.resume_gate.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !*released {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (guard, _) = self.resume_gate.1.wait_timeout(released, rem).unwrap();
                released = guard;
            }
        } else if throttle {
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut q = self.tx_queue.lock().unwrap();
        let mut sent = 0usize;
        while let Some((meta, pkt)) = q.pop_front() {
            match emit(meta, &pkt) {
                Ok(()) => sent += 1,
                Err(_) => {
                    q.push_front((meta, pkt));
                    break;
                }
            }
        }
        sent
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

#[test]
fn shm_nic_pump_pause_for_snapshot_exact_cursor_drain_zero_loss_zero_dup() {
    let cfg = default_shm_nic_ring_config().with_spin_iters(0);
    let (port, warden) = SharedMemNicPort::pair_with_ring_config(cfg).expect("create shm pair");

    const WARMUP_FRAMES: usize = 20;
    const INITIAL_STREAM: u32 = 10;
    const TOTAL_STREAM: u32 = 40;

    let (driver_raw, warmup_rx, pause_hit_rx) =
        SnapshotPumpDriver::new(WARMUP_FRAMES, INITIAL_STREAM as usize);
    let driver = Arc::new(driver_raw);

    let pump_cfg = WardenNicPumpConfig {
        rx_batch_size: 4,
        rx_poll_timeout: Duration::from_millis(20),
        default_timer_interval: None,
        ..WardenNicPumpConfig::default()
    };
    let mut pump = WardenShmNicPump::spawn(
        warden,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        pump_cfg,
    )
    .expect("spawn snapshot pump");

    // Step 1: Warmup burst (> 80 KiB) so ring byte cursors are far past zero before migration.
    let mut warm_payload = vec![0x3Cu8; 4_096];
    warm_payload[0..4].copy_from_slice(b"WARM");
    for _ in 0..WARMUP_FRAMES {
        port.try_send(&NicFrame::new_ip(warm_payload.clone()))
            .expect("send warmup frame");
    }
    warmup_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver received all warmup frames");
    // Wait briefly until RX thread publishes the updated consumer cursor after `process_rx_batch`.
    let cursor_wait_start = Instant::now();
    while pump.rx_consumer_idx() < port.rx_producer_idx() {
        assert!(
            cursor_wait_start.elapsed() < Duration::from_secs(2),
            "timed out waiting for warmup rx_consumer_idx sync"
        );
        thread::yield_now();
    }
    assert_eq!(pump.rx_consumer_idx(), port.rx_producer_idx());
    assert!(pump.rx_consumer_idx() > 80_000);

    let make_snap_frame = |id: u32| -> NicFrame {
        let mut p = Vec::with_capacity(64);
        p.extend_from_slice(b"SNAP");
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&[0x77u8; 56]);
        NicFrame::new_ip(p)
    };
    let parse_snap_id = |payload: &[u8]| -> u32 {
        assert_eq!(&payload[0..4], b"SNAP");
        u32::from_be_bytes(payload[4..8].try_into().unwrap())
    };

    // Step 2: Push initial frames [0..10] and wait until driver holds at the end of batch #3.
    for id in 0..INITIAL_STREAM {
        port.try_send(&make_snap_frame(id))
            .expect("send initial stream frame");
    }
    pause_hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver reached pause point");

    // Step 3: While RX thread is paused inside `process_rx_batch`, queue 30 MORE in-flight RX
    // frames [10..40] into `port` AND 3 outbound TX frames into `driver` (without manually calling
    // `wake_tx`, verifying `pause_for_snapshot` flushes pending TX frames before returning).
    for id in INITIAL_STREAM..TOTAL_STREAM {
        port.try_send(&make_snap_frame(id))
            .expect("send in-flight stream frame");
    }
    driver.enqueue_tx(b"final-tx-0".to_vec());
    driver.enqueue_tx(b"final-tx-1".to_vec());
    driver.enqueue_tx(b"final-tx-2".to_vec());

    // Release the driver gate shortly after `pause_for_snapshot()` sets `rx_stop = true`, so RX
    // thread exits cleanly right after finishing batch #3 without touching in-flight frames!
    let driver_release = Arc::clone(&driver);
    let release_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        driver_release.release_gate();
    });

    let frozen_cursor = pump.pause_for_snapshot();
    release_thread.join().unwrap();

    // `pause_for_snapshot()` must keep the switch-side ring OPEN (not `STATE_CLOSED`) so
    // `Switch::begin_move_out` GRO flush and `drain_rx_from_checked` succeed cleanly!
    assert!(!pump.is_running());
    assert!(
        !port.is_closed(),
        "pause_for_snapshot must not close switch-side SharedMemNicPort"
    );
    assert_eq!(frozen_cursor % 8, 0);
    assert!(
        frozen_cursor < port.rx_producer_idx(),
        "expected unconsumed in-flight RX frames past frozen cursor ({frozen_cursor} vs {})",
        port.rx_producer_idx()
    );

    // Step 4: Verify all 3 pending TX frames were flushed to the switch during `pause_for_snapshot`.
    let mut tx_drained = Vec::new();
    assert_eq!(port.tx_dequeue_batch(&mut tx_drained, 16), 3);
    assert_eq!(tx_drained[0].payload, b"final-tx-0");
    assert_eq!(tx_drained[1].payload, b"final-tx-1");
    assert_eq!(tx_drained[2].payload, b"final-tx-2");

    // Step 5: Drain unconsumed in-flight RX frames directly from `SharedMemNicPort` using the
    // exact frozen cursor returned by `pause_for_snapshot()`.
    let drained_rx = port
        .drain_rx_from_checked(frozen_cursor)
        .expect("drain_rx_from_checked must succeed with exact frozen cursor");
    assert!(
        !drained_rx.is_empty(),
        "expected unconsumed in-flight RX frames to be drained"
    );

    let mut combined_ids = driver.received_ids.lock().unwrap().clone();
    let drained_ids: Vec<u32> = drained_rx
        .iter()
        .map(|f| parse_snap_id(&f.payload))
        .collect();
    combined_ids.extend(drained_ids);

    // Exact 0..40 in strict order: ZERO lost frames, ZERO duplicate frames!
    assert_eq!(combined_ids, (0..TOTAL_STREAM).collect::<Vec<_>>());

    // Repeated drain_rx_from_checked and repeated pause_for_snapshot are idempotent.
    assert!(
        port.drain_rx_from_checked(frozen_cursor)
            .expect("second drain")
            .is_empty()
    );
    assert_eq!(pump.pause_for_snapshot(), frozen_cursor);

    // Step 6: Explicit shutdown closes the underlying rings cleanly.
    pump.shutdown();
    assert!(port.is_closed());
}
