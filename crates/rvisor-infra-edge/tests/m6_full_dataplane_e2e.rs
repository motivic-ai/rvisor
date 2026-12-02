#![forbid(unsafe_code)]

//! Wave 3B: Full 3-Crate M6 End-to-End Dataplane Integration Suite
//! (`rvisor-kernel-net` <-> `rvisor-worker-switch` <-> `rvisor-infra-edge`).
//!
//! Bridges real IPv4/IPv6 packets between `rvisor_kernel_net::stack::NetStack`
//! (`drain_tx_batch` / `process_rx_batch`, `rx_consumer_idx`) and real `rvisor-ring`
//! shared-memory SPSC rings (`SharedMemNicPort` + `WardenShmNicHandle`) attached to
//! real `Switch` instances (`127.0.0.1:0` UDP `RVTN` v2 tunnels with HMAC-SHA256)
//! and real `EdgeUdpNode` + `PortBlockAllocator` + `SniProxyServer` +
//! `ControlStreamRouter` (`127.0.0.1:0`).
//!
//! Zero mocked TCP state machines; every test exchanges real wire IP/TCP/UDP/ICMP/DNS/TLS
//! frames across all three crates.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr as StdSocketAddr, TcpListener, TcpStream,
    UdpSocket,
};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::aead::{self, AES_128_GCM, AES_256_GCM, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey as AgreePubKey, X25519};
use ring::digest;
use ring::hkdf::{self, HKDF_SHA256, HKDF_SHA384};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey as VerifyPubKey};

use rvisor_infra_edge::control_stream::{
    ControlAuthToken, ControlRouterConfig, ControlStreamKind, ControlStreamRouter,
    DEFAULT_CONTROL_PREFIX_48, DEFAULT_MAX_REPLAY_BYTES, ResumableControlClient,
    WardenControlEndpoint,
};
use rvisor_infra_edge::packet::{
    ICMP_CODE_FRAG_NEEDED, ICMP_DEST_UNREACHABLE, build_ipv4_icmp_error,
};
use rvisor_infra_edge::port_blocks::{
    AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
};
use rvisor_infra_edge::router::{
    DEFAULT_UDP_SOCKET_BUF_BYTES as EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES, EdgeRouter,
    EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, SandboxLocation,
    configure_udp_socket_buffers as configure_edge_udp_socket_buffers,
};
use rvisor_infra_edge::sni_proxy::{
    InMemorySniDirectory, SniProxyConfig, SniProxyServer, SniTarget,
};
use rvisor_infra_edge::tunnel::{
    TunnelFlags as EdgeTunnelFlags, TunnelHeader as EdgeTunnelHeader,
    encode_intra_region_frame_into,
};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, IPPROTO_TCP, MsgFlags, Readiness, SOL_SOCKET, SandboxEpoch, net_errno,
};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_LOCAL_IPV4, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId,
    SandboxId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::nat::{DomainPolicy, EgressPortBlock, build_test_tls_client_hello};
use rvisor_kernel_net::stack::{NetStack, SnapshotMode};
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::tls::{
    CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA, CONTENT_TYPE_CHANGE_CIPHER_SPEC,
    CONTENT_TYPE_HANDSHAKE, CertId, DecryptedRecord, HANDSHAKE_TYPE_KEY_UPDATE, IngressMode,
    IngressTlsRouter, KeyUpdateRequest, PerJobRateLimit, PortTlsPolicy, RecordLayerError,
    RemoteSigner, SnapshotKind, TLS13_SERVER_VERIFY_PREFIX, Tls13CipherSuite, Tls13RecordLayer,
    Tls13ServerConfig, Tls13ServerHandshake, TlsCertChain, TlsConnStatus, TlsSignatureScheme,
    WorkerPrivateKey, WorkerRemoteSigner, compute_tls13_nonce, tcp_read_decrypted_app_data,
};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, ChecksumMode, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS,
    NIC_FLAG_EGRESS, NIC_FLAG_GSO, NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NicFrameMeta as NetNicMeta,
    VecTxSink,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    AliasDirectory, DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_HTTPS, DedicatedIngressIp,
    DnsMessage, DnsRecord, EgressBlock, EgressPolicy, ImportedSandboxState, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup, ManualClock, MeshSet,
    MonotonicClock, NicFrame, NicFrameFlags, NicPort, RCODE_NOERROR, RCODE_REFUSED, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, WardenShmNicHandle, build_dns_query, build_ipv4_tcp_packet,
    build_ipv6_tcp_packet, build_svcb_rdata, svcb_rdata_has_ech, tcp_flags,
};

// ============================================================================
// ID & NicFrameMeta Conversion Helpers
// ============================================================================

#[inline]
const fn to_net_job_id(id: JobId) -> NetJobId {
    NetJobId::new(id.shard, id.sequence)
}

#[inline]
fn net_meta_to_ring_meta(m: NetNicMeta) -> RingNicMeta {
    // Assert 1:1 bit parity between rvisor-kernel-net and rvisor-ring flag constants.
    debug_assert_eq!(NIC_FLAG_TX_CSUM, rvisor_ring::NIC_FLAG_TX_CSUM);
    debug_assert_eq!(NIC_FLAG_RX_CSUM, rvisor_ring::NIC_FLAG_RX_CSUM);
    debug_assert_eq!(NIC_FLAG_GSO, rvisor_ring::NIC_FLAG_GSO);
    debug_assert_eq!(
        NIC_FLAG_DEDICATED_INGRESS,
        rvisor_ring::NIC_FLAG_DEDICATED_INGRESS
    );
    debug_assert_eq!(NIC_FLAG_EGRESS, rvisor_ring::NIC_FLAG_EGRESS);
    debug_assert_eq!(
        NIC_FLAG_CONTROL_ENDPOINT,
        rvisor_ring::NIC_FLAG_CONTROL_ENDPOINT
    );
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
fn switch_frame_to_net_meta(frame: &NicFrame) -> NetNicMeta {
    let mut flags = 0u16;
    if frame.header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    if frame
        .header
        .flags
        .contains(NicFrameFlags::DEDICATED_INGRESS)
    {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    NetNicMeta::new(flags, 0, frame.payload.len() as u32)
}

// ============================================================================
// WardenNetNode: Bridges real NetStack <-> real rvisor-ring WardenShmNicHandle
// ============================================================================

struct WardenNetNode {
    stack: NetStack,
    warden_nic: WardenShmNicHandle,
    pending_tx: VecDeque<CapturedFrame>,
    now_us: u64,
    tx_frames_sent: u64,
    tx_gso_frames_sent: u64,
    rx_frames_received: u64,
    rx_gro_frames_received: u64,
    rx_control_frames: Vec<NicFrame>,
}

impl WardenNetNode {
    fn new(stack: NetStack, warden_nic: WardenShmNicHandle, start_us: u64) -> Self {
        Self {
            stack,
            warden_nic,
            pending_tx: VecDeque::new(),
            now_us: start_us,
            tx_frames_sent: 0,
            tx_gso_frames_sent: 0,
            rx_frames_received: 0,
            rx_gro_frames_received: 0,
            rx_control_frames: Vec::new(),
        }
    }

    fn from_restored(stack: NetStack, warden_nic: WardenShmNicHandle, start_us: u64) -> Self {
        Self::new(stack, warden_nic, start_us)
    }

    /// Drain frames from `NetStack` and transmit them across the real `rvisor-ring`
    /// shared-memory SPSC TX ring using interoperable 16-byte `NicFrameMeta` framing.
    fn pump_tx(&mut self) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us);
        for frame in sink.frames {
            self.pending_tx.push_back(frame);
        }

        let mut sent = 0usize;
        while let Some(frame) = self.pending_tx.pop_front() {
            let meta = net_meta_to_ring_meta(frame.meta);
            match self.warden_nic.tx_send_meta(meta, &frame.bytes) {
                Ok(_) => {
                    if frame.meta.has_flag(NIC_FLAG_GSO) {
                        self.tx_gso_frames_sent += 1;
                    }
                    self.tx_frames_sent += 1;
                    sent += 1;
                }
                Err(e) if e.is_would_block() => {
                    self.pending_tx.push_front(frame);
                    break;
                }
                Err(e) => panic!("warden_nic.tx_send_meta failed unexpectedly: {e}"),
            }
        }
        sent
    }

    /// Receive up to `max_frames` from `WardenShmNicHandle` (real `rvisor-ring` RX SPSC ring),
    /// feed data-plane frames into `NetStack::process_rx_batch`, and synchronize `NetStack`'s
    /// parked `rx_consumer_idx` to the exact `rvisor-ring` shared-memory consumer byte cursor.
    fn pump_rx(&mut self, max_frames: usize) -> usize {
        let mut raw_batch = Vec::with_capacity(max_frames.min(64));
        for _ in 0..max_frames {
            match self.warden_nic.try_recv() {
                Ok(frame) => raw_batch.push(frame),
                Err(e) if e.is_would_block() => break,
                Err(e) => panic!("warden_nic.try_recv failed unexpectedly: {e}"),
            }
        }
        if raw_batch.is_empty() {
            return 0;
        }

        let count = raw_batch.len();
        let mut data_frames = Vec::with_capacity(count);
        for frame in raw_batch {
            if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                self.rx_control_frames.push(frame);
                continue;
            }
            if frame.header.flags.contains(NicFrameFlags::GRO_COALESCED) {
                self.rx_gro_frames_received += 1;
            }
            self.rx_frames_received += 1;
            let meta = switch_frame_to_net_meta(&frame);
            data_frames.push((meta, frame.payload));
        }

        if !data_frames.is_empty() {
            let refs: Vec<(NetNicMeta, &[u8])> = data_frames
                .iter()
                .map(|(m, b)| (*m, b.as_slice()))
                .collect();
            let _ = self.stack.process_rx_batch(&refs, self.now_us);
        }

        // Park the exact shared-memory ring consumer byte cursor inside NetStack!
        self.stack
            .set_rx_consumer_idx(self.warden_nic.rx_consumer_idx());
        count
    }

    fn advance_and_poll_timers(&mut self, delta_us: u64) {
        self.now_us += delta_us;
        let _ = self.stack.poll_timers(self.now_us);
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.warden_nic.rx_consumer_idx()
    }
}

// ============================================================================
// InternetPeerNode: External internet peer running a real NetStack over UDP
// ============================================================================

struct InternetPeerNode {
    stack: NetStack,
    udp_sock: UdpSocket,
    edge_internet_addr: StdSocketAddr,
    now_us: u64,
    rx_packets: u64,
    tx_packets: u64,
    rx_bytes: u64,
    tx_bytes: u64,
}

impl InternetPeerNode {
    fn new(
        peer_ipv4: Ipv4Addr,
        udp_sock: UdpSocket,
        edge_internet_addr: StdSocketAddr,
        cfg: TcpConfig,
    ) -> Self {
        udp_sock
            .set_nonblocking(true)
            .expect("internet peer udp nonblocking");
        let _ = configure_edge_udp_socket_buffers(
            &udp_sock,
            EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES,
            EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES,
        );
        let ident = SandboxNetworkIdentity::new(
            SandboxId::new(99, 1),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            peer_ipv4,
            SandboxEpoch::INITIAL,
        );
        let stack = NetStack::new(ident, 4, cfg);
        Self {
            stack,
            udp_sock,
            edge_internet_addr,
            now_us: 1_000_000,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }

    fn pump(&mut self) -> usize {
        let mut work = 0usize;
        let mut rx_bufs = Vec::new();
        let mut tmp = [0u8; 65_536];
        for _ in 0..256 {
            match self.udp_sock.recv_from(&mut tmp) {
                Ok((n, _)) => {
                    self.rx_bytes += n as u64;
                    rx_bufs.push(tmp[..n].to_vec());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("internet peer recv_from failed: {e}"),
            }
        }
        if !rx_bufs.is_empty() {
            self.rx_packets += rx_bufs.len() as u64;
            work += rx_bufs.len();
            let refs: Vec<(NetNicMeta, &[u8])> = rx_bufs
                .iter()
                .map(|b| (NetNicMeta::new(0, 0, b.len() as u32), b.as_slice()))
                .collect();
            let _ = self.stack.process_rx_batch(&refs, self.now_us);
        }

        let mut tx_sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut tx_sink, self.now_us);
        for frame in tx_sink.frames {
            self.udp_sock
                .send_to(&frame.bytes, self.edge_internet_addr)
                .expect("internet peer send_to edge");
            self.tx_bytes += frame.bytes.len() as u64;
            self.tx_packets += 1;
            work += 1;
        }
        work
    }

    fn send_raw_to_edge(&self, raw_ip_pkt: &[u8]) {
        self.udp_sock
            .send_to(raw_ip_pkt, self.edge_internet_addr)
            .expect("send raw IP packet to edge");
    }
}

// ============================================================================
// Cluster & Polling Helpers
// ============================================================================

struct TestCluster {
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<rvisor_worker_switch::MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    inter_region_key: [u8; 32],
    policy_token_key: [u8; 32],
    intra_region_key: Option<[u8; 32]>,
}

impl TestCluster {
    fn new(intra_region_key: Option<[u8; 32]>) -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
            aliases: Arc::new(InMemoryAliasDirectory::new()),
            upstream: Arc::new(rvisor_worker_switch::MockUpstreamResolver::new()),
            clock: Arc::new(ManualClock::new(10_000)),
            inter_region_key: [0x5Au8; 32],
            policy_token_key: [0xC3u8; 32],
            intra_region_key,
        }
    }

    fn spawn_switch(
        &self,
        worker_id: u64,
        region_id: u16,
        edge_tunnel_addr: Option<StdSocketAddr>,
    ) -> Switch {
        let mut cfg = SwitchConfig::new(
            worker_id,
            region_id,
            self.inter_region_key,
            self.policy_token_key,
        );
        cfg.tunnel_crypto.intra_region_key = self.intra_region_key;
        if let Some(edge_addr) = edge_tunnel_addr {
            cfg.edge_addrs.insert(region_id, edge_addr);
            cfg.default_edge_addr = Some(edge_addr);
            cfg.authenticated_edges.insert(edge_addr);
        }
        let transport = Arc::new(
            UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
        );
        Switch::new(
            cfg,
            transport,
            Arc::clone(&self.locations) as Arc<dyn LocationLookup>,
            Arc::clone(&self.aliases) as Arc<dyn AliasDirectory>,
            Arc::clone(&self.upstream) as Arc<dyn UpstreamResolver>,
            Arc::clone(&self.clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("spawn switch")
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_sandbox(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        epoch: PlacementEpoch,
        egress_blocks: Vec<EgressBlock>,
        dedicated_ingress_ips: Vec<DedicatedIngressIp>,
        egress_policy: EgressPolicy,
        tcp_cfg: TcpConfig,
    ) -> (Ipv6Addr, Arc<SharedMemNicPort>, WardenNetNode) {
        let (port, warden_nic) = SharedMemNicPort::pair().expect("create rvisor-ring shm nic");
        let port = Arc::new(port);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch,
                lease_deadline_ms: u64::MAX,
                egress_blocks,
                dedicated_ingress_ips,
                egress_policy,
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::clone(&port) as Arc<dyn NicPort>,
                imported_state: None,
            })
            .expect("register sandbox on switch");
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

        let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_id));
        assert_eq!(ident.ipv6_addr, ipv6, "NetStack and Switch IPv6 must match");
        let stack = NetStack::new(ident, 4, tcp_cfg);
        let node = WardenNetNode::new(stack, warden_nic, 1_000_000);
        (ipv6, port, node)
    }
}

fn pump_network_once(
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    peer: Option<&mut InternetPeerNode>,
) -> usize {
    let mut work = 0usize;
    for node in nodes.iter_mut() {
        work += node.pump_tx();
    }
    for sw in switches {
        work += sw.poll_once();
    }
    if let Some(p) = peer {
        work += p.pump();
        for sw in switches {
            work += sw.poll_once();
        }
    }
    for node in nodes.iter_mut() {
        work += node.pump_rx(64);
        work += node.pump_tx();
    }
    for sw in switches {
        work += sw.poll_once();
    }
    work
}

fn pump_until(
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    mut peer: Option<&mut InternetPeerNode>,
    timeout: Duration,
    mut pred: impl FnMut(&[&mut WardenNetNode], Option<&InternetPeerNode>) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let mut idle_iters = 0u32;
    while !pred(nodes, peer.as_deref()) {
        let work = pump_network_once(nodes, switches, peer.as_deref_mut());
        if pred(nodes, peer.as_deref()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for M6 dataplane condition after {timeout:?}"
        );
        if work == 0 {
            idle_iters += 1;
            if idle_iters.is_multiple_of(5) {
                for node in nodes.iter_mut() {
                    node.advance_and_poll_timers(5_000);
                }
                if let Some(p) = peer.as_deref_mut() {
                    p.now_us += 5_000;
                    let _ = p.stack.poll_timers(p.now_us);
                }
            }
            thread::sleep(Duration::from_millis(1));
        } else {
            idle_iters = 0;
        }
    }
}

const LINUX_EAGAIN: i32 = 11;
const LINUX_EACCES: i32 = 13;
const LINUX_SO_ERROR: i32 = 4;
const LINUX_TCP_NODELAY: i32 = 1;

/// Drain all available bytes from a `NetStack` TCP socket into `out` (returns `true` on EOF).
fn tcp_drain_nonblocking(
    stack: &NetStack,
    sock: TcpSocketId,
    now_us: u64,
    out: &mut Vec<u8>,
) -> bool {
    let mut buf = [0u8; 32_768];
    loop {
        match stack.tcp_recv(sock, &mut buf, false, now_us) {
            Ok((0, _)) => return true,
            Ok((n, _)) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.0 == LINUX_EAGAIN => return false,
            Err(e) => panic!("unexpected tcp_recv error: {e:?}"),
        }
    }
}

/// Send all of `data` on a `NetStack` TCP socket, pumping the full network between chunks.
fn tcp_send_all_pumped(
    sender_idx: usize,
    sock: TcpSocketId,
    data: &[u8],
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    mut peer: Option<&mut InternetPeerNode>,
) {
    let mut off = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while off < data.len() {
        let now_us = nodes[sender_idx].now_us;
        match nodes[sender_idx].stack.tcp_send(sock, &data[off..], now_us) {
            Ok((n, _)) if n > 0 => {
                off += n;
            }
            Ok(_) => {}
            Err(e) if e.0 == LINUX_EAGAIN => {}
            Err(e) => panic!("tcp_send failed: {e:?}"),
        }
        let work = pump_network_once(nodes, switches, peer.as_deref_mut());
        if work == 0 {
            nodes[sender_idx].advance_and_poll_timers(2_000);
            thread::sleep(Duration::from_micros(200));
        }
        assert!(
            Instant::now() < deadline,
            "timed out sending TCP payload (sent {off}/{} bytes)",
            data.len()
        );
    }
}

// ============================================================================
// Self-contained X.509 Ed25519 Certificate & RFC 8446 TLS 1.3 Test Client
// (backed solely by `ring` — supports >2 KiB PQ ClientHello + KeyUpdate!)
// ============================================================================

struct TestCertBundle {
    cert_der: Vec<u8>,
    public_key_bytes: Vec<u8>,
    pkcs8_der: Vec<u8>,
}

impl TestCertBundle {
    fn generate_ed25519(dns_name: &str) -> Self {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let pub_bytes = kp.public_key().as_ref().to_vec();

        let alg = der_seq(&[der_tlv(0x06, &[0x2b, 0x65, 0x70])]);
        let spki = der_seq(&[alg.clone(), der_bit_string(0, &pub_bytes)]);
        let mut serial = [0u8; 8];
        rng.fill(&mut serial).unwrap();
        serial[0] = (serial[0] & 0x7f) | 0x01;

        let name = der_seq(&[der_set(&[der_seq(&[
            der_tlv(0x06, &[0x55, 0x04, 0x03]),
            der_tlv(0x0c, dns_name.as_bytes()),
        ])])]);
        let validity = der_seq(&[
            der_tlv(0x17, b"200101000000Z"),
            der_tlv(0x17, b"491231235959Z"),
        ]);
        let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
        let tbs = der_seq(&[
            version,
            der_tlv(0x02, &serial),
            alg.clone(),
            name.clone(),
            validity,
            name,
            spki,
        ]);
        let sig = kp.sign(&tbs);
        let cert_der = der_seq(&[tbs, alg, der_bit_string(0, sig.as_ref())]);

        Self {
            cert_der,
            public_key_bytes: pub_bytes,
            pkcs8_der: doc.as_ref().to_vec(),
        }
    }

    fn worker_key(&self) -> WorkerPrivateKey {
        WorkerPrivateKey::from_ed25519_pkcs8(&self.pkcs8_der).unwrap()
    }

    fn cert_chain(&self) -> TlsCertChain {
        TlsCertChain {
            cert_chain_der: vec![self.cert_der.clone()],
            signature_scheme: TlsSignatureScheme::Ed25519,
        }
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + content.len());
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_bit_string(unused_bits: u8, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(unused_bits);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

struct ClientHkdfLen(usize);
impl hkdf::KeyType for ClientHkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn c_aead_alg(suite: Tls13CipherSuite) -> &'static aead::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 => &AES_128_GCM,
        Tls13CipherSuite::Aes256GcmSha384 => &AES_256_GCM,
        Tls13CipherSuite::ChaCha20Poly1305Sha256 => &CHACHA20_POLY1305,
    }
}

fn c_hkdf_alg(suite: Tls13CipherSuite) -> hkdf::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => HKDF_SHA256,
        Tls13CipherSuite::Aes256GcmSha384 => HKDF_SHA384,
    }
}

fn c_hmac_alg(suite: Tls13CipherSuite) -> hmac::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
            hmac::HMAC_SHA256
        }
        Tls13CipherSuite::Aes256GcmSha384 => hmac::HMAC_SHA384,
    }
}

fn c_digest_alg(suite: Tls13CipherSuite) -> &'static digest::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
            &digest::SHA256
        }
        Tls13CipherSuite::Aes256GcmSha384 => &digest::SHA384,
    }
}

fn c_hkdf_extract(suite: Tls13CipherSuite, salt: Option<&[u8]>, ikm: &[u8]) -> Vec<u8> {
    let zeros = vec![0u8; suite.hash_len()];
    let key = hmac::Key::new(c_hmac_alg(suite), salt.unwrap_or(&zeros));
    hmac::sign(&key, ikm).as_ref().to_vec()
}

fn c_hkdf_expand_label(
    suite: Tls13CipherSuite,
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    len: usize,
) -> Vec<u8> {
    let mut info = Vec::with_capacity(2 + 1 + 6 + label.len() + 1 + context.len());
    info.extend_from_slice(&(len as u16).to_be_bytes());
    info.push((6 + label.len()) as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label);
    info.push(context.len() as u8);
    info.extend_from_slice(context);

    let prk = hkdf::Prk::new_less_safe(c_hkdf_alg(suite), secret);
    let mut out = vec![0u8; len];
    prk.expand(&[&info], ClientHkdfLen(len))
        .unwrap()
        .fill(&mut out)
        .unwrap();
    out
}

fn c_derive_key_iv(suite: Tls13CipherSuite, secret: &[u8]) -> (LessSafeKey, [u8; 12]) {
    let key = c_hkdf_expand_label(suite, secret, b"key", &[], suite.key_len());
    let iv_vec = c_hkdf_expand_label(suite, secret, b"iv", &[], 12);
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&iv_vec);
    let cipher = LessSafeKey::new(aead::UnboundKey::new(c_aead_alg(suite), &key).unwrap());
    (cipher, iv)
}

fn c_encrypt_record(
    key: &LessSafeKey,
    iv: &[u8; 12],
    seq: &mut u64,
    inner_type: u8,
    plaintext: &[u8],
) -> Vec<u8> {
    let enc_len = plaintext.len() + 1 + 16;
    let hdr = [
        CONTENT_TYPE_APPLICATION_DATA,
        0x03,
        0x03,
        (enc_len >> 8) as u8,
        (enc_len & 0xff) as u8,
    ];
    let mut payload = Vec::with_capacity(plaintext.len() + 1 + 16);
    payload.extend_from_slice(plaintext);
    payload.push(inner_type);
    let nonce = Nonce::assume_unique_for_key(compute_tls13_nonce(iv, *seq));
    let tag = key
        .seal_in_place_separate_tag(nonce, Aad::from(&hdr), &mut payload)
        .unwrap();
    payload.extend_from_slice(tag.as_ref());
    *seq += 1;

    let mut wire = Vec::with_capacity(5 + payload.len());
    wire.extend_from_slice(&hdr);
    wire.extend_from_slice(&payload);
    wire
}

fn c_decrypt_record(
    key: &LessSafeKey,
    iv: &[u8; 12],
    seq: &mut u64,
    hdr: &[u8; 5],
    ct_and_tag: &mut [u8],
) -> (u8, Vec<u8>) {
    let nonce = Nonce::assume_unique_for_key(compute_tls13_nonce(iv, *seq));
    let plain = key
        .open_in_place(nonce, Aad::from(hdr), ct_and_tag)
        .expect("client AEAD open failed");
    *seq += 1;
    let ct_pos = plain.iter().rposition(|&b| b != 0).expect("inner type");
    (plain[ct_pos], plain[..ct_pos].to_vec())
}

struct TestTls13Client {
    suite: Tls13CipherSuite,
    sni: String,
    expected_cert_der: Vec<u8>,
    expected_pub_key: Vec<u8>,
    legacy_session_id: [u8; 32],
    x25519_priv: Option<EphemeralPrivateKey>,
    transcript_msgs: Vec<u8>,
    rx_buf: Vec<u8>,
    c_app_secret: Vec<u8>,
    s_app_secret: Vec<u8>,
    tx_key: Option<LessSafeKey>,
    tx_iv: [u8; 12],
    tx_seq: u64,
    rx_key: Option<LessSafeKey>,
    rx_iv: [u8; 12],
    rx_seq: u64,
}

impl TestTls13Client {
    fn new(suite: Tls13CipherSuite, sni: &str, expected: &TestCertBundle) -> Self {
        let rng = SystemRandom::new();
        let mut sid = [0u8; 32];
        rng.fill(&mut sid).unwrap();
        Self {
            suite,
            sni: sni.to_owned(),
            expected_cert_der: expected.cert_der.clone(),
            expected_pub_key: expected.public_key_bytes.clone(),
            legacy_session_id: sid,
            x25519_priv: None,
            transcript_msgs: Vec::new(),
            rx_buf: Vec::new(),
            c_app_secret: Vec::new(),
            s_app_secret: Vec::new(),
            tx_key: None,
            tx_iv: [0u8; 12],
            tx_seq: 0,
            rx_key: None,
            rx_iv: [0u8; 12],
            rx_seq: 0,
        }
    }

    /// Build a real RFC 8446 ClientHello with optional >2 KiB PQ hybrid key_share
    /// (`0x11ec` X25519MLKEM768 dummy share BEFORE SNI + real X25519 share).
    fn build_client_hello(&mut self, pq_extra_bytes: usize) -> Vec<u8> {
        let rng = SystemRandom::new();
        let mut random = [0u8; 32];
        rng.fill(&mut random).unwrap();

        let mut body = Vec::with_capacity(256 + pq_extra_bytes);
        body.extend_from_slice(&[0x03, 0x03]);
        body.extend_from_slice(&random);
        body.push(32);
        body.extend_from_slice(&self.legacy_session_id);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&self.suite.wire_id().to_be_bytes());
        body.extend_from_slice(&[1, 0]);

        let mut exts = Vec::new();

        // key_share FIRST (with optional >2 KiB PQ X25519MLKEM768 share pushing SNI past 2 KiB!)
        let priv_k = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
        let pub_k = priv_k.compute_public_key().unwrap();
        let pub_bytes = pub_k.as_ref().to_vec();
        self.x25519_priv = Some(priv_k);

        let mut ks_entries = Vec::new();
        if pq_extra_bytes > 0 {
            ks_entries.extend_from_slice(&0x11ecu16.to_be_bytes());
            ks_entries.extend_from_slice(&(pq_extra_bytes as u16).to_be_bytes());
            ks_entries.extend(std::iter::repeat_n(0x42u8, pq_extra_bytes));
        }
        ks_entries.extend_from_slice(&0x001du16.to_be_bytes());
        ks_entries.extend_from_slice(&32u16.to_be_bytes());
        ks_entries.extend_from_slice(&pub_bytes);

        exts.extend_from_slice(&0x0033u16.to_be_bytes());
        exts.extend_from_slice(&((2 + ks_entries.len()) as u16).to_be_bytes());
        exts.extend_from_slice(&(ks_entries.len() as u16).to_be_bytes());
        exts.extend_from_slice(&ks_entries);

        // SNI (appears AFTER the PQ key share!)
        let name = self.sni.as_bytes();
        let list_len = 1 + 2 + name.len();
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&((2 + list_len) as u16).to_be_bytes());
        exts.extend_from_slice(&(list_len as u16).to_be_bytes());
        exts.push(0);
        exts.extend_from_slice(&(name.len() as u16).to_be_bytes());
        exts.extend_from_slice(name);

        // supported_versions = [TLS 1.3]
        exts.extend_from_slice(&0x002bu16.to_be_bytes());
        exts.extend_from_slice(&3u16.to_be_bytes());
        exts.push(2);
        exts.extend_from_slice(&0x0304u16.to_be_bytes());

        // supported_groups = [x25519mlkem768, x25519]
        exts.extend_from_slice(&0x000au16.to_be_bytes());
        exts.extend_from_slice(&6u16.to_be_bytes());
        exts.extend_from_slice(&4u16.to_be_bytes());
        exts.extend_from_slice(&0x11ecu16.to_be_bytes());
        exts.extend_from_slice(&0x001du16.to_be_bytes());

        // signature_algorithms = [ed25519]
        exts.extend_from_slice(&0x000du16.to_be_bytes());
        exts.extend_from_slice(&4u16.to_be_bytes());
        exts.extend_from_slice(&2u16.to_be_bytes());
        exts.extend_from_slice(&TlsSignatureScheme::Ed25519.wire_id().to_be_bytes());

        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);

        let mut hs = Vec::with_capacity(4 + body.len());
        hs.push(1);
        let l = body.len();
        hs.extend_from_slice(&[
            ((l >> 16) & 0xff) as u8,
            ((l >> 8) & 0xff) as u8,
            (l & 0xff) as u8,
        ]);
        hs.extend_from_slice(&body);
        self.transcript_msgs = hs.clone();

        let mut rec = Vec::with_capacity(5 + hs.len());
        rec.extend_from_slice(&[
            CONTENT_TYPE_HANDSHAKE,
            0x03,
            0x01,
            (hs.len() >> 8) as u8,
            (hs.len() & 0xff) as u8,
        ]);
        rec.extend_from_slice(&hs);
        rec
    }

    /// Feed incoming server flight bytes; returns `Some(client_finished_flight)` once the
    /// complete ServerHello + encrypted flight (`EE`, `Cert`, `CertVerify`, `ServerFinished`)
    /// has arrived and been cryptographically verified.
    fn try_process_server_flight(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        self.rx_buf.extend_from_slice(data);
        // Walk complete records without consuming until we have ServerHello + at least 1 encrypted flight
        // carrying ServerFinished.
        let mut cursor = 0usize;
        let mut sh_end = None;
        let mut saw_encrypted = false;
        while cursor + 5 <= self.rx_buf.len() {
            let rtype = self.rx_buf[cursor];
            let rlen =
                u16::from_be_bytes([self.rx_buf[cursor + 3], self.rx_buf[cursor + 4]]) as usize;
            if cursor + 5 + rlen > self.rx_buf.len() {
                return None;
            }
            if rtype == CONTENT_TYPE_HANDSHAKE && sh_end.is_none() {
                sh_end = Some(cursor + 5 + rlen);
            } else if rtype == CONTENT_TYPE_APPLICATION_DATA {
                saw_encrypted = true;
            }
            cursor += 5 + rlen;
        }
        if sh_end.is_none() || !saw_encrypted {
            return None;
        }

        // Snapshot rx_buf in case encrypted handshake messages span multiple records still in flight.
        let saved_buf = self.rx_buf.clone();
        let saved_transcript = self.transcript_msgs.clone();

        let sh_msg = loop {
            let rtype = self.rx_buf[0];
            let rlen = u16::from_be_bytes([self.rx_buf[3], self.rx_buf[4]]) as usize;
            let payload: Vec<u8> = self.rx_buf.drain(..5 + rlen).skip(5).collect();
            if rtype == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                continue;
            }
            assert_eq!(rtype, CONTENT_TYPE_HANDSHAKE);
            break payload;
        };

        let sid_len = sh_msg[38] as usize;
        assert_eq!(&sh_msg[39..39 + sid_len], &self.legacy_session_id);
        let mut pos = 39 + sid_len;
        let selected_suite = u16::from_be_bytes([sh_msg[pos], sh_msg[pos + 1]]);
        assert_eq!(selected_suite, self.suite.wire_id());
        pos += 3;
        let exts_len = u16::from_be_bytes([sh_msg[pos], sh_msg[pos + 1]]) as usize;
        pos += 2;
        let mut ext_slice = &sh_msg[pos..pos + exts_len];
        let mut server_x25519 = None;
        while !ext_slice.is_empty() {
            let et = u16::from_be_bytes([ext_slice[0], ext_slice[1]]);
            let el = u16::from_be_bytes([ext_slice[2], ext_slice[3]]) as usize;
            let body = &ext_slice[4..4 + el];
            ext_slice = &ext_slice[4 + el..];
            if et == 0x0033 {
                server_x25519 = Some(&body[4..36]);
            }
        }
        let server_pub = server_x25519.expect("server X25519 key share");

        // Peek private key? Wait: we cannot clone EphemeralPrivateKey, so check if encrypted
        // flight is complete FIRST by checking total records! Actually `Tls13ServerHandshake`
        // emits the entire encrypted server flight in a single record (or back-to-back in one flush).
        // Let's verify all complete encrypted records are present before agreeing ephemeral key.
        // We already ensured no partial trailing record; check whether `ServerFinished` will appear.
        self.transcript_msgs.extend_from_slice(&sh_msg);
        let hash_ch_sh = digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);

        let priv_k = self.x25519_priv.take().expect("client x25519 priv");
        let shared =
            agreement::agree_ephemeral(priv_k, &AgreePubKey::new(&X25519, server_pub), |km| {
                km.to_vec()
            })
            .unwrap();

        let hlen = self.suite.hash_len();
        let zeros = vec![0u8; hlen];
        let empty_hash = digest::digest(c_digest_alg(self.suite), &[]);
        let early = c_hkdf_extract(self.suite, None, &zeros);
        let derived_early =
            c_hkdf_expand_label(self.suite, &early, b"derived", empty_hash.as_ref(), hlen);
        let hs_secret = c_hkdf_extract(self.suite, Some(&derived_early), &shared);
        let c_hs_sec = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"c hs traffic",
            hash_ch_sh.as_ref(),
            hlen,
        );
        let s_hs_sec = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"s hs traffic",
            hash_ch_sh.as_ref(),
            hlen,
        );
        let derived_hs = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"derived",
            empty_hash.as_ref(),
            hlen,
        );
        let master = c_hkdf_extract(self.suite, Some(&derived_hs), &zeros);

        let (s_hs_key, s_hs_iv) = c_derive_key_iv(self.suite, &s_hs_sec);
        let mut s_hs_seq = 0u64;

        let mut hs_plain = Vec::new();
        while self.rx_buf.len() >= 5 {
            let hdr: [u8; 5] = self.rx_buf[..5].try_into().unwrap();
            let rlen = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            if self.rx_buf.len() < 5 + rlen {
                break;
            }
            let mut rec: Vec<u8> = self.rx_buf.drain(..5 + rlen).collect();
            if hdr[0] == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                continue;
            }
            assert_eq!(hdr[0], CONTENT_TYPE_APPLICATION_DATA);
            let (inner_type, content) =
                c_decrypt_record(&s_hs_key, &s_hs_iv, &mut s_hs_seq, &hdr, &mut rec[5..]);
            assert_eq!(inner_type, CONTENT_TYPE_HANDSHAKE);
            hs_plain.extend_from_slice(&content);
        }

        let mut cur = hs_plain.as_slice();
        let (mut got_ee, mut got_cert, mut got_cv, mut got_sf) = (false, false, false, false);
        while !cur.is_empty() {
            let mtype = cur[0];
            let mlen = u32::from_be_bytes([0, cur[1], cur[2], cur[3]]) as usize;
            let full_msg = &cur[..4 + mlen];
            let body = &cur[4..4 + mlen];
            cur = &cur[4 + mlen..];
            match mtype {
                8 => {
                    got_ee = true;
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                11 => {
                    got_cert = true;
                    let cert_len = u32::from_be_bytes([0, body[4], body[5], body[6]]) as usize;
                    assert_eq!(&body[7..7 + cert_len], self.expected_cert_der.as_slice());
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                15 => {
                    got_cv = true;
                    let slen = u16::from_be_bytes([body[2], body[3]]) as usize;
                    let sig = &body[4..4 + slen];
                    let hash_up_to_cert =
                        digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
                    let mut verify_msg = Vec::with_capacity(98 + hlen);
                    verify_msg.extend_from_slice(&TLS13_SERVER_VERIFY_PREFIX);
                    verify_msg.extend_from_slice(hash_up_to_cert.as_ref());
                    VerifyPubKey::new(&ED25519, &self.expected_pub_key)
                        .verify(&verify_msg, sig)
                        .expect("Ed25519 CertificateVerify failed");
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                20 => {
                    got_sf = true;
                    let hash_up_to_cv =
                        digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
                    let fin_key =
                        c_hkdf_expand_label(self.suite, &s_hs_sec, b"finished", &[], hlen);
                    let hkey = hmac::Key::new(c_hmac_alg(self.suite), &fin_key);
                    hmac::verify(&hkey, hash_up_to_cv.as_ref(), body)
                        .expect("ServerFinished MAC failed");
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                other => panic!("unexpected handshake message {other}"),
            }
        }
        assert!(
            got_ee && got_cert && got_cv && got_sf,
            "incomplete server handshake flight (saved_len={}, transcript_len={})",
            saved_buf.len(),
            saved_transcript.len()
        );

        let hash_sf = digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
        self.c_app_secret =
            c_hkdf_expand_label(self.suite, &master, b"c ap traffic", hash_sf.as_ref(), hlen);
        self.s_app_secret =
            c_hkdf_expand_label(self.suite, &master, b"s ap traffic", hash_sf.as_ref(), hlen);
        let (tx_k, tx_iv) = c_derive_key_iv(self.suite, &self.c_app_secret);
        let (rx_k, rx_iv) = c_derive_key_iv(self.suite, &self.s_app_secret);
        self.tx_key = Some(tx_k);
        self.tx_iv = tx_iv;
        self.tx_seq = 0;
        self.rx_key = Some(rx_k);
        self.rx_iv = rx_iv;
        self.rx_seq = 0;

        let c_fin_key = c_hkdf_expand_label(self.suite, &c_hs_sec, b"finished", &[], hlen);
        let c_hkey = hmac::Key::new(c_hmac_alg(self.suite), &c_fin_key);
        let c_mac = hmac::sign(&c_hkey, hash_sf.as_ref());
        let mut cf_msg = Vec::with_capacity(4 + hlen);
        cf_msg.extend_from_slice(&[20, 0, 0, hlen as u8]);
        cf_msg.extend_from_slice(c_mac.as_ref());

        let (c_hs_key, c_hs_iv) = c_derive_key_iv(self.suite, &c_hs_sec);
        let mut c_hs_seq = 0u64;
        let mut out = Vec::new();
        out.extend_from_slice(&[CONTENT_TYPE_CHANGE_CIPHER_SPEC, 0x03, 0x03, 0, 1, 1]);
        out.extend_from_slice(&c_encrypt_record(
            &c_hs_key,
            &c_hs_iv,
            &mut c_hs_seq,
            CONTENT_TYPE_HANDSHAKE,
            &cf_msg,
        ));
        Some(out)
    }

    fn encrypt_app(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let key = self.tx_key.as_ref().unwrap();
        c_encrypt_record(
            key,
            &self.tx_iv,
            &mut self.tx_seq,
            CONTENT_TYPE_APPLICATION_DATA,
            plaintext,
        )
    }

    fn initiate_key_update(&mut self, req: KeyUpdateRequest) -> Vec<u8> {
        let msg = [HANDSHAKE_TYPE_KEY_UPDATE, 0, 0, 1, req as u8];
        let wire = c_encrypt_record(
            self.tx_key.as_ref().unwrap(),
            &self.tx_iv,
            &mut self.tx_seq,
            CONTENT_TYPE_HANDSHAKE,
            &msg,
        );
        self.c_app_secret = c_hkdf_expand_label(
            self.suite,
            &self.c_app_secret,
            b"traffic upd",
            &[],
            self.suite.hash_len(),
        );
        let (tx_k, tx_iv) = c_derive_key_iv(self.suite, &self.c_app_secret);
        self.tx_key = Some(tx_k);
        self.tx_iv = tx_iv;
        self.tx_seq = 0;
        wire
    }

    /// Decrypts server TLS 1.3 records, handling RFC 8446 §4.6.3 `KeyUpdate` ratchets
    /// automatically and returning `(app_plaintext, key_update_response_records)`.
    fn decrypt_server_bytes(&mut self, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        self.rx_buf.extend_from_slice(data);
        let mut app_plain = Vec::new();
        let mut ku_responses = Vec::new();

        while self.rx_buf.len() >= 5 {
            let hdr: [u8; 5] = self.rx_buf[..5].try_into().unwrap();
            let rlen = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            if self.rx_buf.len() < 5 + rlen {
                break;
            }
            let mut rec: Vec<u8> = self.rx_buf.drain(..5 + rlen).collect();
            let (inner_type, content) = c_decrypt_record(
                self.rx_key.as_ref().unwrap(),
                &self.rx_iv,
                &mut self.rx_seq,
                &hdr,
                &mut rec[5..],
            );
            match inner_type {
                CONTENT_TYPE_APPLICATION_DATA => app_plain.extend_from_slice(&content),
                CONTENT_TYPE_HANDSHAKE => {
                    assert_eq!(content.len(), 5);
                    assert_eq!(content[0], HANDSHAKE_TYPE_KEY_UPDATE);
                    let req = KeyUpdateRequest::from_u8(content[4]).unwrap();
                    self.s_app_secret = c_hkdf_expand_label(
                        self.suite,
                        &self.s_app_secret,
                        b"traffic upd",
                        &[],
                        self.suite.hash_len(),
                    );
                    let (rx_k, rx_iv) = c_derive_key_iv(self.suite, &self.s_app_secret);
                    self.rx_key = Some(rx_k);
                    self.rx_iv = rx_iv;
                    self.rx_seq = 0;
                    if req == KeyUpdateRequest::UpdateRequested {
                        ku_responses.extend_from_slice(
                            &self.initiate_key_update(KeyUpdateRequest::UpdateNotRequested),
                        );
                    }
                }
                CONTENT_TYPE_ALERT => {
                    assert_eq!(content, [1, 0]);
                }
                other => panic!("unexpected server inner type {other}"),
            }
        }
        (app_plain, ku_responses)
    }
}

// ============================================================================
// M6 Demo 1: Cross-Worker IPv6 TCP + Switch DNS Resolution + 64 KiB GSO/GRO
// ============================================================================

#[test]
fn m6_demo_1_cross_worker_ipv6_tcp_dns_and_64k_gso_gro() {
    let intra_key = Some([0x7Au8; 32]);
    let cluster = TestCluster::new(intra_key);
    let sw1 = cluster.spawn_switch(1, 1, None);
    let sw2 = cluster.spawn_switch(2, 1, None);

    let tenant_id = 10u64;
    let network_id = 100u64;
    let job_a = JobId::new(1, 1001);
    let job_b = JobId::new(1, 1002);

    // Enable 64 KiB GSO on both NetStack instances!
    let gso_cfg = TcpConfig {
        gso_enabled: true,
        checksum: ChecksumMode::Software,
        ..Default::default()
    };

    let (ipv6_a, _port_a, mut node_a) = cluster.attach_sandbox(
        &sw1,
        job_a,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        gso_cfg,
    );
    let (ipv6_b, _port_b, mut node_b) = cluster.attach_sandbox(
        &sw2,
        job_b,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        gso_cfg,
    );
    assert_ne!(ipv6_a, ipv6_b);

    // Register tenant-scoped alias "backend.rvisor.internal" -> job_b.
    cluster
        .aliases
        .set_alias(tenant_id, 0, network_id, "backend", job_b);

    // 1. Sandbox A resolves "backend.rvisor.internal" through Switch 1's DNS proxy (`fd00:7276:0002::53`).
    let dns_sock = node_a.stack.udp_socket(AF_INET6).unwrap();
    let dns_query = build_dns_query(0x4242, "backend.rvisor.internal", DNS_TYPE_AAAA);
    let dns_dst = NetSocketAddr::v6(sw1.address_config().dns_ipv6.octets(), 53);
    node_a
        .stack
        .udp_sendto(dns_sock, &dns_query, Some(dns_dst), node_a.now_us)
        .unwrap();

    let mut dns_reply_buf = [0u8; 512];
    let mut dns_reply_len = 0usize;
    pump_until(
        &mut [&mut node_a, &mut node_b],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            if let Ok((n, _, _)) =
                nodes[0]
                    .stack
                    .udp_recvfrom(dns_sock, &mut dns_reply_buf, MsgFlags::EMPTY)
            {
                dns_reply_len = n;
                true
            } else {
                false
            }
        },
    );
    let dns_resp = DnsMessage::parse(&dns_reply_buf[..dns_reply_len]).expect("parse DNS reply");
    assert_eq!(dns_resp.id, 0x4242);
    assert_eq!(dns_resp.flags & 0x000f, RCODE_NOERROR);
    let aaaa = dns_resp
        .answers
        .iter()
        .find(|r| r.rtype == DNS_TYPE_AAAA)
        .expect("AAAA record for backend.rvisor.internal");
    let resolved_b = Ipv6Addr::from(<[u8; 16]>::try_from(aaaa.rdata.as_slice()).unwrap());
    assert_eq!(
        resolved_b, ipv6_b,
        "Switch DNS proxy must resolve alias to Sandbox B's exact bijective /48 IPv6"
    );
    assert_eq!(sw1.stats().dns_queries_handled, 1);

    // 2. Sandbox B listens on [::]:8080; Sandbox A connects via resolved IPv6 over UDP RVTN v2 HMAC tunnel.
    let srv_listen = node_b.stack.tcp_socket(AF_INET6).unwrap();
    node_b
        .stack
        .tcp_bind(srv_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V6, 8080))
        .unwrap();
    node_b.stack.tcp_listen(srv_listen, 16).unwrap();

    let cli_sock = node_a.stack.tcp_socket(AF_INET6).unwrap();
    node_a
        .stack
        .tcp_connect(
            cli_sock,
            NetSocketAddr::v6(resolved_b.octets(), 8080),
            node_a.now_us,
        )
        .unwrap();

    let mut accepted_b = None;
    pump_until(
        &mut [&mut node_a, &mut node_b],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(5),
        |nodes, _| {
            if accepted_b.is_none()
                && let Ok((s, peer_addr)) = nodes[1].stack.tcp_accept(srv_listen)
            {
                assert_eq!(peer_addr.ip, IpAddrBytes::from_v6(ipv6_a));
                accepted_b = Some(s);
            }
            nodes[0].stack.tcp_state(cli_sock) == Some(TcpState::Established)
                && accepted_b.is_some()
        },
    );
    let srv_sock = accepted_b.unwrap();
    assert_eq!(
        node_b.stack.tcp_state(srv_sock),
        Some(TcpState::Established)
    );

    // 3. Transfer a 256 KiB patterned payload exercising 64 KiB GSO segmentation + GRO coalescing!
    let bulk_len: usize = 256 * 1024;
    let payload: Vec<u8> = (0usize..bulk_len)
        .map(|i| ((i.wrapping_mul(131)) ^ (i >> 6) ^ 0x5A) as u8)
        .collect();

    let mut received_b = Vec::with_capacity(bulk_len);
    let mut off = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while received_b.len() < bulk_len {
        if off < bulk_len {
            let chunk_end = (off + 65_536).min(bulk_len);
            if let Ok((n, _)) =
                node_a
                    .stack
                    .tcp_send(cli_sock, &payload[off..chunk_end], node_a.now_us)
            {
                off += n;
            }
        }
        let work = pump_network_once(&mut [&mut node_a, &mut node_b], &[&sw1, &sw2], None);
        let _ = tcp_drain_nonblocking(&node_b.stack, srv_sock, node_b.now_us, &mut received_b);
        if work == 0 {
            node_a.advance_and_poll_timers(2_000);
            node_b.advance_and_poll_timers(2_000);
            thread::sleep(Duration::from_micros(200));
        }
        assert!(
            Instant::now() < deadline,
            "timed out transferring 256 KiB bulk TCP (sent {off}/{bulk_len}, recv {}/{bulk_len})",
            received_b.len()
        );
    }

    assert_eq!(
        received_b, payload,
        "256 KiB cross-worker TCP payload must match byte-for-byte"
    );
    assert!(
        node_a.tx_gso_frames_sent > 0,
        "NetStack A must emit GSO super-packets over SharedMemNicPort"
    );
    assert!(
        sw1.stats().gso_segments_emitted > 0,
        "Switch 1 must segment GSO frames into MSS segments over UDP RVTN v2 tunnel"
    );
    assert!(
        sw2.stats().gro_frames_delivered > 0 && node_b.rx_gro_frames_received > 0,
        "Switch 2 must GRO-coalesce inbound tunnel segments before SharedMemNicPort B"
    );
    assert_eq!(sw1.stats().crypto_auth_drops, 0);
    assert_eq!(sw2.stats().crypto_auth_drops, 0);

    // 4. Clean FIN half-close: A closes write side -> B sees EOF, sends final reply -> A reads reply -> B closes.
    node_a
        .stack
        .tcp_shutdown(cli_sock, false, true, node_a.now_us)
        .unwrap();

    let mut b_saw_eof = false;
    pump_until(
        &mut [&mut node_a, &mut node_b],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            let mut tmp = Vec::new();
            if tcp_drain_nonblocking(&nodes[1].stack, srv_sock, nodes[1].now_us, &mut tmp) {
                b_saw_eof = true;
            }
            b_saw_eof && nodes[1].stack.tcp_state(srv_sock) == Some(TcpState::CloseWait)
        },
    );
    assert!(b_saw_eof);

    let reply = b"HALF-CLOSE-ACK-256K-OK";
    tcp_send_all_pumped(
        1,
        srv_sock,
        reply,
        &mut [&mut node_a, &mut node_b],
        &[&sw1, &sw2],
        None,
    );
    node_b.stack.tcp_close(srv_sock, node_b.now_us).unwrap();

    let mut received_a = Vec::new();
    let mut a_saw_eof = false;
    pump_until(
        &mut [&mut node_a, &mut node_b],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            if tcp_drain_nonblocking(&nodes[0].stack, cli_sock, nodes[0].now_us, &mut received_a) {
                a_saw_eof = true;
            }
            a_saw_eof && received_a.len() == reply.len()
        },
    );
    assert_eq!(received_a, reply);
    assert!(a_saw_eof);
    node_a.stack.tcp_close(cli_sock, node_a.now_us).unwrap();
}

// ============================================================================
// M6 Demo 2: Shared Egress Port-Block NAT (Stack -> Switch -> Edge -> Peer -> Return)
//            + Spoof Drop + ICMPv4 Echo + Quoted-Header ICMP PTB & Port Unreachable
// ============================================================================

#[test]
fn m6_demo_2_egress_port_block_nat_edge_return_and_icmp_pmtud() {
    let intra_key = Some([0x7Au8; 32]);
    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let peer_ip = Ipv4Addr::new(203, 0, 113, 50);
    let router_ip = Ipv4Addr::new(203, 0, 113, 1);

    let tenant_id = 11u64;
    let network_id = 110u64;
    let job_a = JobId::new(1, 2001);

    // 1. Allocate a real T10 egress port block via PortBlockAllocator and wire it via PlacementRecord u64!
    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(PortBlockAllocator::new(pool_cfg).unwrap()));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        alloc.allocate_block(PoolId::Shared, job_a, 1_000).unwrap()
    };
    let placement_raw = grant.to_placement_u64();
    let nat_block =
        EgressPortBlock::from_placement_u64(placement_raw, region_id, pool_cfg.port_start);
    assert_eq!(nat_block.public_ipv4, shared_ip);
    assert_eq!(nat_block.block_index, grant.block_index);
    assert_eq!(nat_block.port_base, grant.first_port());
    assert_eq!(nat_block.port_len, grant.port_count);

    // 2. Spawn real EdgeUdpNode backed by AllocatorPortBlockLookup + InternetPeerNode (real NetStack).
    let internet_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_udp_addr = internet_udp.local_addr().unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_udp_addr),
    )
    .expect("spawn EdgeUdpNode");

    let mut internet_peer = InternetPeerNode::new(
        peer_ip,
        internet_udp,
        edge.internet_addr(),
        TcpConfig::default(),
    );

    // 3. Spawn Switch 1 and attach Sandbox A with SharedMemNicPort + NAT block.
    let cluster = TestCluster::new(intra_key);
    let sw1 = cluster.spawn_switch(1, region_id, Some(edge.tunnel_addr()));

    let sw_egress_block = EgressBlock {
        region_id,
        public_ipv4: shared_ip,
        port_base: grant.first_port(),
        port_len: grant.port_count,
    };
    let (_v6, _port_a, mut node_a) = cluster.attach_sandbox(
        &sw1,
        job_a,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![sw_egress_block],
        vec![],
        EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]),
        TcpConfig::default(),
    );
    node_a.stack.add_egress_block(nat_block);
    assert_eq!(node_a.stack.identity().local_ipv4, DEFAULT_LOCAL_IPV4);

    edge_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    // 4. Real TCP + HTTP request/response through Stack NAT -> Switch -> Edge -> Internet Peer -> Return!
    let peer_http_listen = internet_peer.stack.tcp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .tcp_bind(
            peer_http_listen,
            NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 80),
        )
        .unwrap();
    internet_peer
        .stack
        .tcp_listen(peer_http_listen, 16)
        .unwrap();

    let cli_http = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_connect(
            cli_http,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 80),
            node_a.now_us,
        )
        .unwrap();

    let mut peer_accepted = None;
    let mut observed_mapped_port = 0u16;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(5),
        |nodes, peer| {
            let p = peer.unwrap();
            if peer_accepted.is_none()
                && let Ok((s, src_addr)) = p.stack.tcp_accept(peer_http_listen)
            {
                assert_eq!(
                    src_addr.ip,
                    IpAddrBytes::from_v4(shared_ip),
                    "internet peer MUST see shared public IPv4, never sandbox 100.64.0.2"
                );
                assert!(
                    grant.contains_port(src_addr.port),
                    "mapped source port {} must fall inside T10 grant {}..={}",
                    src_addr.port,
                    grant.first_port(),
                    grant.last_port()
                );
                observed_mapped_port = src_addr.port;
                peer_accepted = Some(s);
            }
            nodes[0].stack.tcp_state(cli_http) == Some(TcpState::Established)
                && peer_accepted.is_some()
        },
    );
    let peer_http_conn = peer_accepted.unwrap();

    let http_req = b"GET /hello HTTP/1.1\r\nHost: peer.example\r\n\r\n";
    tcp_send_all_pumped(
        0,
        cli_http,
        http_req,
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
    );
    let mut peer_req_buf = Vec::new();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |_, peer| {
            let p = peer.unwrap();
            let _ = tcp_drain_nonblocking(&p.stack, peer_http_conn, p.now_us, &mut peer_req_buf);
            peer_req_buf.len() >= http_req.len()
        },
    );
    assert_eq!(peer_req_buf, http_req);

    let http_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello-world";
    internet_peer
        .stack
        .tcp_send(peer_http_conn, http_resp, internet_peer.now_us)
        .unwrap();
    let mut cli_resp_buf = Vec::new();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            let _ = tcp_drain_nonblocking(
                &nodes[0].stack,
                cli_http,
                nodes[0].now_us,
                &mut cli_resp_buf,
            );
            cli_resp_buf.len() >= http_resp.len()
        },
    );
    assert_eq!(cli_resp_buf, http_resp);
    assert!(edge.metrics().egress_returns_routed > 0);

    // 5. Real UDP datagram round-trip through NAT -> Switch -> Edge -> Peer -> Return!
    let peer_udp = internet_peer.stack.udp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .udp_bind(peer_udp, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 9000))
        .unwrap();

    let cli_udp = node_a.stack.udp_socket(AF_INET).unwrap();
    node_a
        .stack
        .udp_sendto(
            cli_udp,
            b"udp-nat-ping",
            Some(NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 9000)),
            node_a.now_us,
        )
        .unwrap();

    let mut udp_peer_buf = [0u8; 128];
    let mut udp_peer_from = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |_, peer| {
            let p = peer.unwrap();
            if let Ok((n, from, _)) =
                p.stack
                    .udp_recvfrom(peer_udp, &mut udp_peer_buf, MsgFlags::EMPTY)
            {
                assert_eq!(&udp_peer_buf[..n], b"udp-nat-ping");
                assert_eq!(from.ip, IpAddrBytes::from_v4(shared_ip));
                assert!(grant.contains_port(from.port));
                udp_peer_from = Some(from);
                true
            } else {
                false
            }
        },
    );
    internet_peer
        .stack
        .udp_sendto(
            peer_udp,
            b"udp-nat-pong",
            udp_peer_from,
            internet_peer.now_us,
        )
        .unwrap();

    let mut udp_cli_buf = [0u8; 128];
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            if let Ok((n, from, _)) =
                nodes[0]
                    .stack
                    .udp_recvfrom(cli_udp, &mut udp_cli_buf, MsgFlags::EMPTY)
            {
                assert_eq!(&udp_cli_buf[..n], b"udp-nat-pong");
                assert_eq!(from.ip, IpAddrBytes::from_v4(peer_ip));
                assert_eq!(from.port, 9000);
                true
            } else {
                false
            }
        },
    );

    // 6. Real ICMPv4 Echo Request / Echo Reply through NAT -> Switch -> Edge -> Peer -> Return!
    let cli_icmp = node_a.stack.icmp_socket(AF_INET).unwrap();
    node_a
        .stack
        .icmp_bind(cli_icmp, IpAddrBytes::from_v4(DEFAULT_LOCAL_IPV4), 0x1234)
        .unwrap();
    node_a
        .stack
        .icmp_send_echo(
            cli_icmp,
            IpAddrBytes::from_v4(peer_ip),
            7,
            b"icmp-nat-echo-payload",
            node_a.now_us,
        )
        .unwrap();

    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            if let Ok(msg) = nodes[0].stack.icmp_recv_echo(cli_icmp) {
                assert_eq!(msg.src_ip, IpAddrBytes::from_v4(peer_ip));
                assert_eq!(msg.echo_id, 0x1234);
                assert_eq!(msg.echo_seq, 7);
                assert_eq!(msg.payload, b"icmp-nat-echo-payload");
                true
            } else {
                false
            }
        },
    );

    // 7. Forged packet using a source port OUTSIDE Sandbox A's block MUST be dropped by Switch 1!
    let peer_rx_before_spoof = internet_peer.rx_packets;
    let forged_port = grant.last_port().wrapping_add(1);
    let forged_pkt = build_ipv4_tcp_packet(
        shared_ip,
        peer_ip,
        forged_port,
        80,
        10,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    node_a
        .warden_nic
        .tx_send(&NicFrame::new_ip(forged_pkt))
        .unwrap();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(2),
        |_, _| sw1.stats().spoofed_egress_drops == 1,
    );
    assert_eq!(internet_peer.rx_packets, peer_rx_before_spoof);

    // 8. ICMPv4 Fragmentation Needed (PTB, MTU=1380) quoting the NAT'd TCP flow traverses
    //    EdgeUdpNode -> Switch 1 -> SharedMemNicPort -> NetStack A reverse-NAT -> updates TCP PMTU!
    let quoted_tcp = build_ipv4_tcp_packet(
        shared_ip,
        peer_ip,
        observed_mapped_port,
        80,
        2_000,
        5_000,
        tcp_flags::ACK,
        65535,
        b"oversize-segment",
    );
    let icmp_ptb = build_ipv4_icmp_error(
        router_ip,
        shared_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1380,
        &quoted_tcp,
    );
    internet_peer.send_raw_to_edge(&icmp_ptb);

    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            nodes[0]
                .stack
                .tcp_engine()
                .warm_row(cli_http)
                .is_some_and(|w| w.pmtu == 1380)
        },
    );
    assert_eq!(edge.metrics().icmp_errors_routed, 1);

    // 9. Real ICMPv4 Port Unreachable emitted by InternetPeerNode for a closed UDP port (9999)
    //    traverses EdgeUdpNode -> Switch 1 -> NetStack A reverse-NAT -> delivers ECONNREFUSED!
    let udp_err_sock = node_a.stack.udp_socket(AF_INET).unwrap();
    node_a
        .stack
        .udp_connect(
            udp_err_sock,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 9999),
        )
        .unwrap();
    node_a
        .stack
        .udp_sendto(udp_err_sock, b"hit-closed-port", None, node_a.now_us)
        .unwrap();

    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            let mut err_bytes = [0u8; 4];
            if let Ok(4) = nodes[0].stack.udp_getsockopt(
                udp_err_sock,
                SOL_SOCKET,
                LINUX_SO_ERROR,
                &mut err_bytes,
            ) {
                let so_err = i32::from_ne_bytes(err_bytes);
                if so_err != 0 {
                    assert_eq!(so_err, net_errno::ECONNREFUSED.0);
                    return true;
                }
            }
            false
        },
    );
    assert_eq!(edge.metrics().icmp_errors_routed, 2);
}

// ============================================================================
// M6 Demo 3: Live Migration Cutover Keeping Active TCP + TLS 1.3 Alive
//            (Switch 1 -> Switch 2, Edge Moved, SharedMemNicPort, NetStack,
//             Tls13RecordLayer Standby Commit + Post-Migration KeyUpdate)
// ============================================================================

#[test]
fn m6_demo_3_live_migration_cutover_tcp_and_tls13_with_key_update() {
    let intra_key = Some([0x7Au8; 32]);
    let region_id = 1u16;
    let dedicated_ip = Ipv4Addr::new(198, 51, 100, 77);
    let peer_ip = Ipv4Addr::new(203, 0, 113, 60);

    let tenant_id = 12u64;
    let network_id = 120u64;
    let job_a = JobId::new(1, 3001);

    // 1. Spawn EdgeUdpNode with dedicated public IPv4 -> Sandbox A, plus external peer NetStack.
    let internet_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_udp_addr = internet_udp.local_addr().unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    edge_dir.set_dedicated_ip(IpAddr::V4(dedicated_ip), LookupResult::Found(job_a));
    let mut local_dedicated = HashSet::new();
    local_dedicated.insert(IpAddr::V4(dedicated_ip));

    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            local_dedicated_ips: local_dedicated,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        edge_dir.clone(),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_udp_addr),
    )
    .expect("spawn EdgeUdpNode");

    let mut internet_peer = InternetPeerNode::new(
        peer_ip,
        internet_udp,
        edge.internet_addr(),
        TcpConfig::default(),
    );

    // 2. Spawn Switch 1 (worker 1) and Switch 2 (worker 2).
    let cluster = TestCluster::new(intra_key);
    let sw1 = cluster.spawn_switch(1, region_id, Some(edge.tunnel_addr()));
    let sw2 = cluster.spawn_switch(2, region_id, Some(edge.tunnel_addr()));

    let ded_entry = DedicatedIngressIp {
        region_id,
        ip: IpAddr::V4(dedicated_ip),
    };
    let egress_policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]);

    let (_v6, port1, mut node_a) = cluster.attach_sandbox(
        &sw1,
        job_a,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![],
        vec![ded_entry],
        egress_policy.clone(),
        TcpConfig::default(),
    );
    node_a
        .stack
        .add_dedicated_ingress_ip(IpAddr::V4(dedicated_ip));

    edge_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    // 3. Establish TWO active TCP streams over NetStack <-> SharedMemNicPort <-> Switch 1 <-> Edge <-> Peer:
    //    - Stream 1 (:443): real RFC 8446 TLS 1.3 session via WorkerRemoteSigner (private key stays in worker!)
    //    - Stream 2 (:8080): plain active TCP stream
    let tls_listen = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_bind(tls_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 443))
        .unwrap();
    node_a.stack.tcp_listen(tls_listen, 16).unwrap();

    let plain_listen = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_bind(
            plain_listen,
            NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 8080),
        )
        .unwrap();
    node_a.stack.tcp_listen(plain_listen, 16).unwrap();

    let peer_tls_tcp = internet_peer.stack.tcp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .tcp_connect(
            peer_tls_tcp,
            NetSocketAddr::new(IpAddrBytes::from_v4(dedicated_ip), 443),
            internet_peer.now_us,
        )
        .unwrap();

    let peer_plain_tcp = internet_peer.stack.tcp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .tcp_connect(
            peer_plain_tcp,
            NetSocketAddr::new(IpAddrBytes::from_v4(dedicated_ip), 8080),
            internet_peer.now_us,
        )
        .unwrap();

    let (mut srv_tls_tcp, mut srv_plain_tcp) = (None, None);
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(5),
        |nodes, peer| {
            let p = peer.unwrap();
            if srv_tls_tcp.is_none()
                && let Ok((s, _)) = nodes[0].stack.tcp_accept(tls_listen)
            {
                srv_tls_tcp = Some(s);
            }
            if srv_plain_tcp.is_none()
                && let Ok((s, _)) = nodes[0].stack.tcp_accept(plain_listen)
            {
                srv_plain_tcp = Some(s);
            }
            srv_tls_tcp.is_some()
                && srv_plain_tcp.is_some()
                && p.stack.tcp_state(peer_tls_tcp) == Some(TcpState::Established)
                && p.stack.tcp_state(peer_plain_tcp) == Some(TcpState::Established)
        },
    );
    let srv_tls_tcp = srv_tls_tcp.unwrap();
    let srv_plain_tcp = srv_plain_tcp.unwrap();

    // Perform full RFC 8446 TLS 1.3 handshake via WorkerRemoteSigner over the real TCP stream!
    let cert = TestCertBundle::generate_ed25519("live-migrate.rvisor.test");
    let cert_id = CertId(101);
    let worker_signer = WorkerRemoteSigner::new(PerJobRateLimit::default());
    worker_signer.register_key(to_net_job_id(job_a), cert_id, cert.worker_key());

    let srv_cfg = Tls13ServerConfig::new(
        to_net_job_id(job_a),
        cert_id,
        TlsSignatureScheme::Ed25519,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker_signer) as Arc<dyn RemoteSigner>,
    );
    let mut server_hs = Tls13ServerHandshake::new(srv_cfg);
    let mut tls_client = TestTls13Client::new(
        Tls13CipherSuite::Aes128GcmSha256,
        "live-migrate.rvisor.test",
        &cert,
    );

    // Client -> Server: ClientHello over real TCP -> Edge -> Switch 1 -> SharedMemNicPort -> NetStack A
    let ch_wire = tls_client.build_client_hello(0);
    internet_peer
        .stack
        .tcp_send(peer_tls_tcp, &ch_wire, internet_peer.now_us)
        .unwrap();

    let mut srv_flight_sent = false;
    let mut srv_rx_buf = Vec::new();
    let mut cli_rx_buf = Vec::new();
    let mut cli_fin_sent = false;
    let mut established_tls = None;

    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(5),
        |nodes, peer| {
            let p = peer.unwrap();
            srv_rx_buf.clear();
            let _ = tcp_drain_nonblocking(
                &nodes[0].stack,
                srv_tls_tcp,
                nodes[0].now_us,
                &mut srv_rx_buf,
            );
            if !srv_rx_buf.is_empty() {
                server_hs.feed_rx(&srv_rx_buf);
            }
            if let Some(est) = server_hs.poll().expect("TLS server handshake poll") {
                established_tls = Some(est);
            }
            let s_tx = server_hs.take_tx();
            if !s_tx.is_empty() {
                nodes[0]
                    .stack
                    .tcp_send(srv_tls_tcp, &s_tx, nodes[0].now_us)
                    .unwrap();
                srv_flight_sent = true;
            }

            if srv_flight_sent && !cli_fin_sent {
                cli_rx_buf.clear();
                let _ = tcp_drain_nonblocking(&p.stack, peer_tls_tcp, p.now_us, &mut cli_rx_buf);
                if !cli_rx_buf.is_empty()
                    && let Some(cf) = tls_client.try_process_server_flight(&cli_rx_buf)
                {
                    p.stack.tcp_send(peer_tls_tcp, &cf, p.now_us).unwrap();
                    cli_fin_sent = true;
                }
            }
            established_tls.is_some()
        },
    );
    let mut tls_layer_a = established_tls.unwrap().record_layer;
    assert_eq!(worker_signer.signed_count(), 1);

    // 4. Exchange encrypted TLS 1.3 records + plain TCP data BEFORE migration.
    let pre_tls_msg = b"pre-migration-encrypted-request-0";
    let pre_tls_ct = tls_client.encrypt_app(pre_tls_msg);
    internet_peer
        .stack
        .tcp_send(peer_tls_tcp, &pre_tls_ct, internet_peer.now_us)
        .unwrap();
    internet_peer
        .stack
        .tcp_send(peer_plain_tcp, b"PLAIN-0|", internet_peer.now_us)
        .unwrap();

    let mut plain_received_total = Vec::new();
    let mut pre_tls_dec = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            let mut raw = Vec::new();
            let _ = tcp_drain_nonblocking(&nodes[0].stack, srv_tls_tcp, nodes[0].now_us, &mut raw);
            if !raw.is_empty() {
                tls_layer_a.push_rx_ciphertext(&raw);
            }
            if pre_tls_dec.is_none()
                && let Some(DecryptedRecord::ApplicationData(pt)) =
                    tls_layer_a.try_decrypt_next().unwrap()
            {
                pre_tls_dec = Some(pt);
            }
            let _ = tcp_drain_nonblocking(
                &nodes[0].stack,
                srv_plain_tcp,
                nodes[0].now_us,
                &mut plain_received_total,
            );
            pre_tls_dec.is_some() && plain_received_total == b"PLAIN-0|"
        },
    );
    assert_eq!(pre_tls_dec.unwrap(), pre_tls_msg);

    let pre_reply_ct = tls_layer_a
        .encrypt_app_data(b"pre-migration-encrypted-reply-0")
        .unwrap();
    node_a
        .stack
        .tcp_send(srv_tls_tcp, &pre_reply_ct, node_a.now_us)
        .unwrap();
    let mut cli_pre_plain = Vec::new();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |_, peer| {
            let p = peer.unwrap();
            let mut raw = Vec::new();
            let _ = tcp_drain_nonblocking(&p.stack, peer_tls_tcp, p.now_us, &mut raw);
            if !raw.is_empty() {
                let (pt, _) = tls_client.decrypt_server_bytes(&raw);
                cli_pre_plain.extend_from_slice(&pt);
            }
            cli_pre_plain == b"pre-migration-encrypted-reply-0"
        },
    );

    // Ensure all delayed ACKs have settled before freeze so rx_consumer_idx == rx_producer_idx
    // and peer sockets have zero unacked data (also enable TCP_NODELAY like real TLS clients).
    let one = 1i32.to_ne_bytes();
    internet_peer
        .stack
        .tcp_setsockopt(
            peer_tls_tcp,
            IPPROTO_TCP,
            LINUX_TCP_NODELAY,
            &one,
            internet_peer.now_us,
        )
        .unwrap();
    internet_peer
        .stack
        .tcp_setsockopt(
            peer_plain_tcp,
            IPPROTO_TCP,
            LINUX_TCP_NODELAY,
            &one,
            internet_peer.now_us,
        )
        .unwrap();
    node_a.advance_and_poll_timers(50_000);
    for _ in 0..16 {
        pump_network_once(&mut [&mut node_a], &[&sw1], Some(&mut internet_peer));
    }

    // 5. FREEZE Sandbox A at exact `rx_consumer_idx` & capture Transient snapshots!
    let frozen_consumer_idx = node_a.rx_consumer_idx();
    assert_eq!(node_a.stack.rx_consumer_idx(), frozen_consumer_idx);

    let stack_snap = node_a.stack.snapshot_transient();
    assert_eq!(stack_snap.mode, SnapshotMode::Transient);
    assert_eq!(stack_snap.rx_consumer_idx, frozen_consumer_idx);

    let tls_snap = tls_layer_a.snapshot(SnapshotKind::Transient);
    let tls_leftover_rx = tls_layer_a.take_buffered_rx_ciphertext();
    assert_eq!(tls_snap.status, TlsConnStatus::Active as u8);

    // 6. WHILE FROZEN (do NOT pump node_a!), peer injects in-flight TLS + plain TCP packets
    //    into EdgeUdpNode -> Switch 1 -> SharedMemNicPort 1 (unconsumed beyond frozen_consumer_idx)!
    let gro_before_freeze = sw1.stats().gro_frames_delivered;
    let inflight_tls_1 = b"in-flight-while-frozen-tls-1";
    let inflight_ct_1 = tls_client.encrypt_app(inflight_tls_1);
    internet_peer
        .stack
        .tcp_send(peer_tls_tcp, &inflight_ct_1, internet_peer.now_us)
        .unwrap();
    internet_peer
        .stack
        .tcp_send(peer_plain_tcp, b"PLAIN-FROZEN-1|", internet_peer.now_us)
        .unwrap();

    // Pump ONLY peer + Switch 1 (NOT node_a!) until BOTH in-flight frames land in SharedMemNicPort 1!
    let deadline = Instant::now() + Duration::from_secs(3);
    while sw1.stats().gro_frames_delivered < gro_before_freeze + 2 {
        internet_peer.pump();
        sw1.poll_once();
        assert!(
            Instant::now() < deadline,
            "timed out queueing in-flight frames in port1"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        port1.rx_producer_idx() > frozen_consumer_idx,
        "in-flight frames must sit unconsumed in SharedMemNicPort 1"
    );

    // 7. Execute L4 cutover: Switch 2 `prepare_move_in`, Switch 1 `begin_move_out(frozen_consumer_idx)`.
    sw2.prepare_move_in(
        job_a,
        PlacementEpoch(2),
        network_id,
        0,
        MeshSet::EMPTY,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in on sw2");

    let move_out = sw1
        .begin_move_out(
            job_a,
            frozen_consumer_idx,
            2,
            sw2.local_tunnel_addr(),
            region_id,
            PlacementEpoch(2),
        )
        .expect("begin_move_out on sw1");
    assert!(
        move_out.drained_frames >= 2,
        "begin_move_out must drain unconsumed in-flight TLS + plain frames (got {})",
        move_out.drained_frames
    );

    // Wait for Switch 2 to receive and buffer the drained frames.
    let expected_drained = move_out.drained_frames as u64;
    let deadline = Instant::now() + Duration::from_secs(3);
    while sw2.stats().move_in_buffered_frames < expected_drained {
        sw2.poll_once();
        assert!(
            Instant::now() < deadline,
            "timed out buffering drained frames on sw2"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // 8. Inject a STRAGGLER packet while Edge STILL caches stale (worker 1, epoch 1)!
    //    Switch 1 must forward straggler to Switch 2 AND send canonical RVTN `Moved` to Edge!
    let straggler_tls_2 = b"straggler-during-cutover-tls-2";
    let straggler_ct_2 = tls_client.encrypt_app(straggler_tls_2);
    internet_peer
        .stack
        .tcp_send(peer_tls_tcp, &straggler_ct_2, internet_peer.now_us)
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while edge.metrics().moved_updates_applied == 0
        || sw1.stats().move_out_stragglers_forwarded == 0
        || sw2.stats().move_in_buffered_frames < expected_drained + 1
    {
        internet_peer.pump();
        sw1.poll_once();
        sw2.poll_once();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for straggler + Moved update"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let updated_loc = edge
        .cached_location(job_a)
        .expect("edge must cache updated location");
    assert_eq!(updated_loc.worker_id, 2);
    assert_eq!(updated_loc.worker_addr, sw2.local_tunnel_addr());
    assert_eq!(updated_loc.epoch, PlacementEpoch(2));

    // 9. Restore NetStack + blue-green standby Tls13RecordLayer on Worker 2!
    let restored_stack =
        NetStack::restore_snapshot(&stack_snap, node_a.stack.config()).expect("restore NetStack");
    let mut tls_layer_b =
        Tls13RecordLayer::from_state_standby(tls_snap).expect("restore standby Tls13RecordLayer");
    if !tls_leftover_rx.is_empty() {
        tls_layer_b.push_rx_ciphertext(&tls_leftover_rx);
    }

    // Prove blue-green standby guard (Hazard S:D11.1): cannot encrypt before commit_standby()!
    assert!(tls_layer_b.is_standby());
    let write_seq_before = tls_layer_b.write_seq();
    assert_eq!(
        tls_layer_b.encrypt_app_data(b"forbidden-while-standby"),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(tls_layer_b.write_seq(), write_seq_before);

    // Retire old warden & commit standby!
    drop(node_a);
    tls_layer_b.commit_standby();
    assert!(!tls_layer_b.is_standby());

    // Attach new SharedMemNicPort on Switch 2!
    let (port2, warden2) = SharedMemNicPort::pair().expect("create shm nic on worker 2");
    let port2 = Arc::new(port2);
    let move_in = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![ded_entry],
            egress_policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port2) as Arc<dyn NicPort>,
            imported_state: Some(ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox on sw2");
    assert!(move_in.delivered_buffered_frames > expected_drained as usize);

    let mut node_a_migrated = WardenNetNode::from_restored(restored_stack, warden2, 2_000_000);

    // 10. Resume on Worker 2: verify ALL in-flight + straggler TLS & plain bytes arrive with ZERO loss/dups,
    //     and ZERO new traffic hits stale Switch 1!
    let sw1_rx_after_move = sw1.stats().tunnel_rx_datagrams;

    let post_tls_3 = b"post-migration-direct-sw2-tls-3";
    let post_ct_3 = tls_client.encrypt_app(post_tls_3);
    internet_peer
        .stack
        .tcp_send(peer_tls_tcp, &post_ct_3, internet_peer.now_us)
        .unwrap();
    internet_peer
        .stack
        .tcp_send(peer_plain_tcp, b"PLAIN-POST-2|", internet_peer.now_us)
        .unwrap();

    let mut migrated_tls_msgs: Vec<Vec<u8>> = Vec::new();
    pump_until(
        &mut [&mut node_a_migrated],
        &[&sw1, &sw2],
        Some(&mut internet_peer),
        Duration::from_secs(5),
        |nodes, _| {
            let mut raw = Vec::new();
            let _ = tcp_drain_nonblocking(&nodes[0].stack, srv_tls_tcp, nodes[0].now_us, &mut raw);
            if !raw.is_empty() {
                tls_layer_b.push_rx_ciphertext(&raw);
            }
            while let Some(rec) = tls_layer_b.try_decrypt_next().unwrap() {
                if let DecryptedRecord::ApplicationData(pt) = rec {
                    migrated_tls_msgs.push(pt);
                }
            }
            let _ = tcp_drain_nonblocking(
                &nodes[0].stack,
                srv_plain_tcp,
                nodes[0].now_us,
                &mut plain_received_total,
            );
            migrated_tls_msgs.len() == 3
                && plain_received_total == b"PLAIN-0|PLAIN-FROZEN-1|PLAIN-POST-2|"
        },
    );
    assert_eq!(migrated_tls_msgs[0], inflight_tls_1);
    assert_eq!(migrated_tls_msgs[1], straggler_tls_2);
    assert_eq!(migrated_tls_msgs[2], post_tls_3);
    assert_eq!(
        sw1.stats().tunnel_rx_datagrams,
        sw1_rx_after_move,
        "after Moved frame, Edge must send directly to Switch 2 with ZERO datagrams to stale Switch 1"
    );

    // 11. Post-migration RFC 8446 §4.6.3 KeyUpdate(UpdateRequested) seamlessly over the migrated connection!
    let gen_before = tls_layer_b.key_update_generation();
    let ku_record = tls_layer_b
        .initiate_key_update(KeyUpdateRequest::UpdateRequested)
        .expect("server initiate KeyUpdate");
    let post_ku_server_msg = b"after-key-update-server-to-client";
    let post_ku_server_ct = tls_layer_b.encrypt_app_data(post_ku_server_msg).unwrap();
    let mut combined = ku_record;
    combined.extend_from_slice(&post_ku_server_ct);
    node_a_migrated
        .stack
        .tcp_send(srv_tls_tcp, &combined, node_a_migrated.now_us)
        .unwrap();

    let mut cli_got_post_ku = Vec::new();
    let mut cli_sent_ku_reply = false;
    pump_until(
        &mut [&mut node_a_migrated],
        &[&sw2],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |_, peer| {
            let p = peer.unwrap();
            let mut raw = Vec::new();
            let _ = tcp_drain_nonblocking(&p.stack, peer_tls_tcp, p.now_us, &mut raw);
            if !raw.is_empty() {
                let (pt, ku_reply) = tls_client.decrypt_server_bytes(&raw);
                cli_got_post_ku.extend_from_slice(&pt);
                if !ku_reply.is_empty() {
                    let post_ku_cli_ct =
                        tls_client.encrypt_app(b"after-key-update-client-to-server");
                    let mut reply_and_data = ku_reply;
                    reply_and_data.extend_from_slice(&post_ku_cli_ct);
                    p.stack
                        .tcp_send(peer_tls_tcp, &reply_and_data, p.now_us)
                        .unwrap();
                    cli_sent_ku_reply = true;
                }
            }
            cli_sent_ku_reply && cli_got_post_ku == post_ku_server_msg
        },
    );

    let mut saw_rx_key_update = false;
    let mut srv_got_post_ku = None;
    pump_until(
        &mut [&mut node_a_migrated],
        &[&sw2],
        Some(&mut internet_peer),
        Duration::from_secs(3),
        |nodes, _| {
            let mut raw = Vec::new();
            let _ = tcp_drain_nonblocking(&nodes[0].stack, srv_tls_tcp, nodes[0].now_us, &mut raw);
            if !raw.is_empty() {
                tls_layer_b.push_rx_ciphertext(&raw);
            }
            while let Some(rec) = tls_layer_b.try_decrypt_next().unwrap() {
                match rec {
                    DecryptedRecord::KeyUpdatedRxOnly => saw_rx_key_update = true,
                    DecryptedRecord::ApplicationData(pt) => srv_got_post_ku = Some(pt),
                    _ => {}
                }
            }
            saw_rx_key_update && srv_got_post_ku.is_some()
        },
    );
    assert_eq!(
        srv_got_post_ku.unwrap(),
        b"after-key-update-client-to-server"
    );
    assert_eq!(tls_layer_b.key_update_generation(), gen_before + 2);
}

// ============================================================================
// M6 Demo 4: Clone Semantics (`on_clone`), Durable Snapshot Secret Stripping &
//            Hazard B:F5.4 Epoll Wake + Surviving Listener on New IPv6
// ============================================================================

#[test]
fn m6_demo_4_clone_semantics_durable_secret_strip_and_epoll_wake() {
    let cluster = TestCluster::new(Some([0x7Au8; 32]));
    let sw1 = cluster.spawn_switch(1, 1, None);

    let tenant_id = 14u64;
    let network_id = 140u64;
    let template_id = JobId::new(1, 4001);
    let peer_id = JobId::new(1, 4002);
    let clone_id = JobId::new(2, 4999);

    let (orig_v6, _port_t, mut node_t) = cluster.attach_sandbox(
        &sw1,
        template_id,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );
    let (peer_v6, _port_p, mut node_p) = cluster.attach_sandbox(
        &sw1,
        peer_id,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );
    let orig_mac = node_t.stack.identity().mac;

    // 1. Configure listening TCP socket, bound UDP socket, DomainPolicy allowlist,
    //    AND an active established TCP + TLS 1.3 connection on template sandbox.
    let listener = node_t.stack.tcp_socket(AF_INET6).unwrap();
    node_t
        .stack
        .tcp_bind(listener, NetSocketAddr::new(IpAddrBytes::UNSPEC_V6, 8080))
        .unwrap();
    node_t.stack.tcp_listen(listener, 16).unwrap();

    let udp_sock = node_t.stack.udp_socket(AF_INET6).unwrap();
    node_t
        .stack
        .udp_bind(udp_sock, NetSocketAddr::new(IpAddrBytes::UNSPEC_V6, 5300))
        .unwrap();

    node_t
        .stack
        .set_domain_policy(DomainPolicy::allowlist_only(&["api.allowed.test"]));

    // Establish active TCP connection (peer -> template :8080) + TLS 1.3 session!
    let peer_conn = node_p.stack.tcp_socket(AF_INET6).unwrap();
    node_p
        .stack
        .tcp_connect(
            peer_conn,
            NetSocketAddr::v6(orig_v6.octets(), 8080),
            node_p.now_us,
        )
        .unwrap();

    let mut active_tcp = None;
    pump_until(
        &mut [&mut node_t, &mut node_p],
        &[&sw1],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            if active_tcp.is_none()
                && let Ok((s, _)) = nodes[0].stack.tcp_accept(listener)
            {
                active_tcp = Some(s);
            }
            active_tcp.is_some()
                && nodes[1].stack.tcp_state(peer_conn) == Some(TcpState::Established)
        },
    );
    let active_tcp = active_tcp.unwrap();

    // Establish real TLS 1.3 record layer over that connection via WorkerRemoteSigner.
    let cert = TestCertBundle::generate_ed25519("template.rvisor.test");
    let cert_id = CertId(44);
    let signer = WorkerRemoteSigner::new(PerJobRateLimit::default());
    signer.register_key(to_net_job_id(template_id), cert_id, cert.worker_key());
    let mut hs = Tls13ServerHandshake::new(Tls13ServerConfig::new(
        to_net_job_id(template_id),
        cert_id,
        TlsSignatureScheme::Ed25519,
        vec![cert.cert_der.clone()],
        Arc::clone(&signer) as Arc<dyn RemoteSigner>,
    ));
    let mut cli = TestTls13Client::new(
        Tls13CipherSuite::Aes128GcmSha256,
        "template.rvisor.test",
        &cert,
    );
    let ch = cli.build_client_hello(0);
    hs.feed_rx(&ch);
    assert!(hs.poll().unwrap().is_none());
    let s_flight = hs.take_tx();
    let cf = cli.try_process_server_flight(&s_flight).unwrap();
    hs.feed_rx(&cf);
    let tls_layer = hs
        .poll()
        .unwrap()
        .expect("TLS 1.3 established")
        .record_layer;

    // 2. Capture DURABLE snapshots of BOTH NetStack and Tls13RecordLayer!
    let pre_epoch = node_t.stack.sandbox_epoch();
    let stack_snap = node_t.stack.snapshot_durable();
    let tls_durable = tls_layer.snapshot(SnapshotKind::Durable);

    assert_eq!(stack_snap.mode, SnapshotMode::Durable);
    assert!(stack_snap.transient_secrets_stripped);

    // Prove ALL TLS secrets are ZEROED and status is Reset!
    assert_eq!(tls_durable.status, TlsConnStatus::Reset as u8);
    assert_eq!(tls_durable.client_app_traffic_secret, [0u8; 48]);
    assert_eq!(tls_durable.server_app_traffic_secret, [0u8; 48]);
    assert_eq!(tls_durable.rx_key, [0u8; 32]);
    assert_eq!(tls_durable.tx_key, [0u8; 32]);
    assert_eq!(tls_durable.rx_iv, [0u8; 12]);
    assert_eq!(tls_durable.tx_iv, [0u8; 12]);

    let mut restored_tls = Tls13RecordLayer::from_state_lazy(tls_durable).unwrap();
    assert_eq!(restored_tls.status(), TlsConnStatus::Reset);
    assert_eq!(
        restored_tls.encrypt_app_data(b"must-fail"),
        Err(RecordLayerError::ConnectionReset)
    );

    // 3. Restore NetStack and call `on_clone(new_job_id)`!
    let clone_stack = NetStack::restore_snapshot(&stack_snap, node_t.stack.config()).unwrap();
    let (reset_count, clone_wakes) = clone_stack.on_clone(to_net_job_id(clone_id));

    assert_eq!(reset_count, 1, "inherited active TCP connection must reset");
    assert_eq!(clone_stack.tcp_state(active_tcp), Some(TcpState::Closed));
    let mut tmp = [0u8; 16];
    assert_eq!(
        clone_stack
            .tcp_recv(active_tcp, &mut tmp, false, 1_000_000)
            .unwrap_err(),
        net_errno::ECONNRESET
    );
    assert!(
        clone_wakes.wakes.iter().any(|w| {
            w.token == active_tcp.wait_token()
                && w.readiness.contains(Readiness::ERR | Readiness::HUP)
        }),
        "on_clone must emit deferred EPOLLERR | EPOLLHUP wake (Hazard B:F5.4)"
    );
    assert!(clone_stack.epoll_needs_rescan(pre_epoch));
    assert!(clone_stack.sandbox_epoch() > pre_epoch);

    // DomainPolicy allowlist survived durable snapshot + clone!
    {
        let g = clone_stack.guardrail().lock().unwrap();
        assert!(g.is_enabled());
        assert!(g.policy().evaluate_host("api.allowed.test"));
        assert!(!g.policy().evaluate_host("evil.denied.test"));
    }

    // eth0 IPv6 & MAC renumbered to `clone_id`; bound UDP & listener survived!
    let clone_ident = clone_stack.identity();
    assert_eq!(clone_ident.sandbox_id, to_net_job_id(clone_id));
    assert_ne!(clone_ident.ipv6_addr, orig_v6);
    assert_ne!(clone_ident.mac, orig_mac);
    assert_eq!(clone_ident.local_ipv4, DEFAULT_LOCAL_IPV4);
    assert_eq!(clone_stack.tcp_state(listener), Some(TcpState::Listen));
    assert!(
        clone_stack
            .udp_poll_readiness(udp_sock)
            .contains(Readiness::OUT)
    );

    // 4. Attach cloned sandbox to Switch 1 on a fresh SharedMemNicPort and accept a BRAND-NEW
    //    real IPv6 TCP connection on its renumbered IPv6 address!
    let (clone_port, clone_warden) = SharedMemNicPort::pair().unwrap();
    let clone_port = Arc::new(clone_port);
    let sw_clone_v6 = sw1
        .register_sandbox(SandboxRegistration {
            job_id: clone_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&clone_port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    assert_eq!(sw_clone_v6, clone_ident.ipv6_addr);

    let mut node_clone = WardenNetNode::from_restored(clone_stack, clone_warden, 2_000_000);

    let peer_new_conn = node_p.stack.tcp_socket(AF_INET6).unwrap();
    node_p
        .stack
        .tcp_connect(
            peer_new_conn,
            NetSocketAddr::v6(sw_clone_v6.octets(), 8080),
            node_p.now_us,
        )
        .unwrap();

    let mut clone_accepted = None;
    pump_until(
        &mut [&mut node_clone, &mut node_p],
        &[&sw1],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            if clone_accepted.is_none()
                && let Ok((s, src)) = nodes[0].stack.tcp_accept(listener)
            {
                assert_eq!(src.ip, IpAddrBytes::from_v6(peer_v6));
                clone_accepted = Some(s);
            }
            clone_accepted.is_some()
                && nodes[1].stack.tcp_state(peer_new_conn) == Some(TcpState::Established)
        },
    );
    let clone_accepted = clone_accepted.unwrap();

    tcp_send_all_pumped(
        1,
        peer_new_conn,
        b"hello-cloned-listener",
        &mut [&mut node_clone, &mut node_p],
        &[&sw1],
        None,
    );
    let mut got = Vec::new();
    pump_until(
        &mut [&mut node_clone, &mut node_p],
        &[&sw1],
        None,
        Duration::from_secs(3),
        |nodes, _| {
            let _ =
                tcp_drain_nonblocking(&nodes[0].stack, clone_accepted, nodes[0].now_us, &mut got);
            got == b"hello-cloned-listener"
        },
    );
}

// ============================================================================
// M6 Demo 5: Ingress Termination Split + PROXY Protocol v2
//            (`SniProxyServer` -> Warden `IngressTlsRouter` -> Guest Plaintext
//             + `PortTlsPolicy::Passthrough` Raw Ciphertext Verification)
// ============================================================================

#[test]
fn m6_demo_5_ingress_tls_split_sni_proxy_and_proxy_v2() {
    let job_id = JobId::new(1, 5001);
    let net_job_id = to_net_job_id(job_id);
    let cert = TestCertBundle::generate_ed25519("term.sandbox.test");
    let cert_id = CertId(7);

    let worker_signer = WorkerRemoteSigner::new(PerJobRateLimit::default());
    worker_signer.register_key(net_job_id, cert_id, cert.worker_key());

    let mut router = IngressTlsRouter::new(
        net_job_id,
        Arc::clone(&worker_signer) as Arc<dyn RemoteSigner>,
    );
    router.register_cert(cert_id, cert.cert_chain());
    router.set_policy(
        443,
        PortTlsPolicy::Terminate {
            guest_port: 8080,
            cert_id,
        },
    );
    router.set_policy(8443, PortTlsPolicy::Passthrough { guest_port: 8443 });
    let router = Arc::new(router);

    // Bind two warden ingress TCP listeners on 127.0.0.1:0 (one for Terminate, one for Passthrough).
    let term_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let term_addr = term_listener.local_addr().unwrap();
    let pass_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let pass_addr = pass_listener.local_addr().unwrap();

    // Start real `rvisor_infra_edge::sni_proxy::SniProxyServer` on 127.0.0.1:0!
    let sni_dir = Arc::new(InMemorySniDirectory::default());
    sni_dir.insert(
        "term.sandbox.test",
        SniTarget {
            job_id,
            backend_addr: term_addr,
            network_id: 1,
        },
    );
    sni_dir.insert(
        "pass.sandbox.test",
        SniTarget {
            job_id,
            backend_addr: pass_addr,
            network_id: 1,
        },
    );

    let mut proxy =
        SniProxyServer::start(SniProxyConfig::default(), sni_dir).expect("start SniProxyServer");
    let proxy_addr = proxy.local_addr();

    // --- Part A: Terminate Path (>2 KiB PQ ClientHello split across small writes) ---
    let router_term = Arc::clone(&router);
    let term_handle = thread::spawn(move || {
        let (mut stream, fallback) = term_listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let accepted = router_term
            .accept_over_tcp(443, &mut stream, fallback)
            .expect("warden accept_over_tcp Terminate");
        assert_eq!(accepted.guest_port, 8080);

        let IngressMode::Terminated {
            mut record_layer,
            server_name,
            cert_id: used_cert,
            ..
        } = accepted.mode
        else {
            panic!("expected IngressMode::Terminated");
        };
        assert_eq!(server_name.as_deref(), Some("term.sandbox.test"));
        assert_eq!(used_cert, CertId(7));

        let req_plain = tcp_read_decrypted_app_data(&mut record_layer, &mut stream)
            .unwrap()
            .expect("decrypted guest plaintext");
        assert_eq!(
            req_plain,
            b"GET /private HTTP/1.1\r\nHost: term.sandbox.test\r\n\r\n"
        );

        let resp_ct = record_layer
            .encrypt_app_data(b"HTTP/1.1 200 OK\r\n\r\nwarden-decrypted-ok")
            .unwrap();
        stream.write_all(&resp_ct).unwrap();
        stream.flush().unwrap();
        accepted.client_peer_addr
    });

    let mut client_tls = TestTls13Client::new(
        Tls13CipherSuite::Aes128GcmSha256,
        "term.sandbox.test",
        &cert,
    );
    let pq_ch = client_tls.build_client_hello(2_100);
    assert!(
        pq_ch.len() > 2048,
        "PQ ClientHello must exceed 2 KiB (actual={})",
        pq_ch.len()
    );

    let mut cli_sock = TcpStream::connect(proxy_addr).unwrap();
    let expected_client_addr = cli_sock.local_addr().unwrap();
    cli_sock.set_nodelay(true).unwrap();
    cli_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // Write the >2 KiB PQ ClientHello in small 37-byte chunks across the SNI proxy!
    for chunk in pq_ch.chunks(37) {
        cli_sock.write_all(chunk).unwrap();
    }
    cli_sock.flush().unwrap();

    // Read server handshake flight from proxy -> verify Ed25519 CertificateVerify -> send Finished + AppData!
    let mut read_buf = [0u8; 4096];
    let cf_flight = loop {
        let n = cli_sock.read(&mut read_buf).unwrap();
        assert!(
            n > 0,
            "unexpected EOF during TLS handshake through SNI proxy"
        );
        if let Some(cf) = client_tls.try_process_server_flight(&read_buf[..n]) {
            break cf;
        }
    };
    let app_ct =
        client_tls.encrypt_app(b"GET /private HTTP/1.1\r\nHost: term.sandbox.test\r\n\r\n");
    cli_sock.write_all(&cf_flight).unwrap();
    cli_sock.write_all(&app_ct).unwrap();
    cli_sock.flush().unwrap();

    let mut resp_plain = Vec::new();
    while resp_plain.len() < b"HTTP/1.1 200 OK\r\n\r\nwarden-decrypted-ok".len() {
        let n = cli_sock.read(&mut read_buf).unwrap();
        assert!(n > 0);
        let (pt, _) = client_tls.decrypt_server_bytes(&read_buf[..n]);
        resp_plain.extend_from_slice(&pt);
    }
    assert_eq!(resp_plain, b"HTTP/1.1 200 OK\r\n\r\nwarden-decrypted-ok");
    drop(cli_sock);

    let guest_seen_peer = term_handle.join().unwrap();
    assert_eq!(
        guest_seen_peer, expected_client_addr,
        "PROXY v2 must present the real external client IP:port to the guest"
    );
    assert_eq!(
        worker_signer.signed_count(),
        1,
        "WorkerRemoteSigner must sign exactly once for Terminate port"
    );

    // --- Part B: Passthrough Path (untouched encrypted bytes, zero remote signer calls) ---
    let mut pass_wire = build_test_tls_client_hello("pass.sandbox.test", 2_100);
    assert!(pass_wire.len() > 2048);
    pass_wire.extend_from_slice(b"OPAQUE_END_TO_END_ENCRYPTED_PAYLOAD_BYTES");
    let expected_pass_wire = pass_wire.clone();

    let router_pass = Arc::clone(&router);
    let pass_handle = thread::spawn(move || {
        let (mut stream, fallback) = pass_listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let accepted = router_pass
            .accept_over_tcp(8443, &mut stream, fallback)
            .expect("warden accept_over_tcp Passthrough");
        assert_eq!(accepted.guest_port, 8443);

        let IngressMode::Passthrough { initial_ciphertext } = accepted.mode else {
            panic!("expected IngressMode::Passthrough");
        };
        let mut all_ct = initial_ciphertext;
        stream.read_to_end(&mut all_ct).unwrap();
        (accepted.client_peer_addr, all_ct)
    });

    let mut pass_cli = TcpStream::connect(proxy_addr).unwrap();
    let expected_pass_client = pass_cli.local_addr().unwrap();
    for chunk in pass_wire.chunks(29) {
        pass_cli.write_all(chunk).unwrap();
    }
    pass_cli.flush().unwrap();
    pass_cli.shutdown(Shutdown::Write).unwrap();

    let (pass_seen_peer, received_ct) = pass_handle.join().unwrap();
    assert_eq!(pass_seen_peer, expected_pass_client);
    assert_eq!(
        received_ct, expected_pass_wire,
        "Passthrough port must deliver encrypted ciphertext untouched bit-for-bit"
    );
    assert_eq!(
        worker_signer.signed_count(),
        1,
        "Passthrough port must NEVER invoke WorkerRemoteSigner"
    );

    let drain = proxy.begin_drain(Duration::from_secs(2));
    assert_eq!(drain.forcibly_reset, 0, "SniProxyServer must drain cleanly");
}

// ============================================================================
// M6 Demo 6: Defense-in-Depth Egress Policy
//            (Switch DNS Proxy + ECH Stripping + Split PQ SNI + In-Stack DomainGuardrail)
// ============================================================================

#[test]
fn m6_demo_6_defense_in_depth_egress_dns_ech_split_pq_sni_and_guardrail() {
    let intra_key = Some([0x7Au8; 32]);
    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 20);
    let allowed_ip = Ipv4Addr::new(203, 0, 113, 80);
    let unapproved_ip = Ipv4Addr::new(203, 0, 113, 99);

    let tenant_id = 16u64;
    let network_id = 160u64;
    let job_a = JobId::new(1, 6001);
    let job_b = JobId::new(1, 6002); // Simulates compromised warden bypassing in-stack guardrail

    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(PortBlockAllocator::new(pool_cfg).unwrap()));
    let (grant_a, grant_b) = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        let ga = alloc.allocate_block(PoolId::Shared, job_a, 1_000).unwrap();
        let gb = alloc.allocate_block(PoolId::Shared, job_b, 1_000).unwrap();
        (ga, gb)
    };

    let internet_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_udp_addr = internet_udp.local_addr().unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_udp_addr),
    )
    .expect("spawn EdgeUdpNode");

    let mut allowed_peer = InternetPeerNode::new(
        allowed_ip,
        internet_udp,
        edge.internet_addr(),
        TcpConfig::default(),
    );
    let peer_listen = allowed_peer.stack.tcp_socket(AF_INET).unwrap();
    allowed_peer
        .stack
        .tcp_bind(peer_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 443))
        .unwrap();
    allowed_peer.stack.tcp_listen(peer_listen, 16).unwrap();

    let cluster = TestCluster::new(intra_key);
    // Upstream DNS records: A + HTTPS (with ECH SvcParamKey=5!) for api.allowed.test, plus evil.denied.test.
    cluster.upstream.add_a("api.allowed.test", allowed_ip, 300);
    let ech_svcb_rdata = build_svcb_rdata(
        1,
        ".",
        &[
            (1, b"\x02h2".as_slice()),                     // ALPN h2 (preserved)
            (5, b"fake-ech-config-list-bytes".as_slice()), // ECH (MUST be stripped!)
        ],
    );
    assert!(svcb_rdata_has_ech(&ech_svcb_rdata));
    cluster.upstream.add_record(
        "api.allowed.test",
        DNS_TYPE_HTTPS,
        DnsRecord {
            name: "api.allowed.test".into(),
            rtype: DNS_TYPE_HTTPS,
            rclass: DNS_CLASS_IN,
            ttl: 300,
            rdata: ech_svcb_rdata,
        },
    );
    cluster
        .upstream
        .add_a("evil.denied.test", Ipv4Addr::new(203, 0, 113, 81), 300);

    let sw1 = cluster.spawn_switch(1, region_id, Some(edge.tunnel_addr()));

    let sw_policy = EgressPolicy::allow_domains(["api.allowed.test"]);
    let (_v6a, _pa, mut node_a) = cluster.attach_sandbox(
        &sw1,
        job_a,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![EgressBlock {
            region_id,
            public_ipv4: shared_ip,
            port_base: grant_a.first_port(),
            port_len: grant_a.port_count,
        }],
        vec![],
        sw_policy.clone(),
        TcpConfig::default(),
    );
    node_a
        .stack
        .add_egress_block(EgressPortBlock::from_placement_u64(
            grant_a.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));
    // Enable in-stack defense-in-depth DomainGuardrail on Sandbox A!
    node_a
        .stack
        .set_domain_policy(DomainPolicy::allowlist_only(&["api.allowed.test"]));

    // Sandbox B has NO in-stack DomainGuardrail (simulating a compromised warden) to prove Switch 1
    // STILL blocks a split PQ ClientHello for evil.denied.test!
    let (_v6b, _pb, mut node_b) = cluster.attach_sandbox(
        &sw1,
        job_b,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![EgressBlock {
            region_id,
            public_ipv4: shared_ip,
            port_base: grant_b.first_port(),
            port_len: grant_b.port_count,
        }],
        vec![],
        sw_policy,
        TcpConfig::default(),
    );
    node_b
        .stack
        .add_egress_block(EgressPortBlock::from_placement_u64(
            grant_b.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));

    for jid in [job_a, job_b] {
        edge_dir.set_location(
            jid,
            LookupResult::Found(SandboxLocation {
                job_id: jid,
                worker_id: 1,
                worker_addr: sw1.local_tunnel_addr(),
                epoch: PlacementEpoch(1),
                network_id,
                region_id,
            }),
        );
    }

    let dns_dst = NetSocketAddr::v6(sw1.address_config().dns_ipv6.octets(), 53);

    // 1. Query HTTPS (type 65) + A records for api.allowed.test via Switch DNS proxy:
    //    verify ECH is stripped and A allowance is learned!
    let dns_a = node_a.stack.udp_socket(AF_INET6).unwrap();
    let q_https = build_dns_query(0x1101, "api.allowed.test", DNS_TYPE_HTTPS);
    node_a
        .stack
        .udp_sendto(dns_a, &q_https, Some(dns_dst), node_a.now_us)
        .unwrap();

    let mut dns_buf = [0u8; 1024];
    let mut rlen = 0usize;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        None,
        Duration::from_secs(2),
        |nodes, _| {
            if let Ok((n, _, _)) = nodes[0]
                .stack
                .udp_recvfrom(dns_a, &mut dns_buf, MsgFlags::EMPTY)
            {
                rlen = n;
                true
            } else {
                false
            }
        },
    );
    let https_resp = DnsMessage::parse(&dns_buf[..rlen]).unwrap();
    assert_eq!(https_resp.flags & 0x000f, RCODE_NOERROR);
    let https_rr = https_resp
        .answers
        .iter()
        .find(|r| r.rtype == DNS_TYPE_HTTPS)
        .expect("HTTPS record returned");
    assert!(
        !svcb_rdata_has_ech(&https_rr.rdata),
        "Switch DNS proxy MUST strip ECH (SvcParamKey 5) from HTTPS/SVCB records"
    );

    let q_a = build_dns_query(0x1102, "api.allowed.test", DNS_TYPE_A);
    node_a
        .stack
        .udp_sendto(dns_a, &q_a, Some(dns_dst), node_a.now_us)
        .unwrap();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        None,
        Duration::from_secs(2),
        |nodes, _| {
            if let Ok((n, _, _)) = nodes[0]
                .stack
                .udp_recvfrom(dns_a, &mut dns_buf, MsgFlags::EMPTY)
            {
                rlen = n;
                true
            } else {
                false
            }
        },
    );
    let a_resp = DnsMessage::parse(&dns_buf[..rlen]).unwrap();
    assert_eq!(a_resp.answers[0].rdata, allowed_ip.octets());

    // Disallowed domain DNS query returns REFUSED!
    let q_evil = build_dns_query(0x1103, "evil.denied.test", DNS_TYPE_A);
    node_a
        .stack
        .udp_sendto(dns_a, &q_evil, Some(dns_dst), node_a.now_us)
        .unwrap();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        None,
        Duration::from_secs(2),
        |nodes, _| {
            if let Ok((n, _, _)) = nodes[0]
                .stack
                .udp_recvfrom(dns_a, &mut dns_buf, MsgFlags::EMPTY)
            {
                rlen = n;
                true
            } else {
                false
            }
        },
    );
    let evil_resp = DnsMessage::parse(&dns_buf[..rlen]).unwrap();
    assert_eq!(evil_resp.flags & 0x000f, RCODE_REFUSED);

    // 2. Allowed domain connection: Sandbox A connects to 203.0.113.80:443 and sends a >2 KiB PQ ClientHello
    //    for api.allowed.test -> passes BOTH in-stack DomainGuardrail AND Switch 1 split-SNI!
    let s_ok = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_connect(
            s_ok,
            NetSocketAddr::new(IpAddrBytes::from_v4(allowed_ip), 443),
            node_a.now_us,
        )
        .unwrap();
    let mut accepted_ok = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(3),
        |nodes, peer| {
            let p = peer.unwrap();
            if accepted_ok.is_none()
                && let Ok((s, _)) = p.stack.tcp_accept(peer_listen)
            {
                accepted_ok = Some(s);
            }
            accepted_ok.is_some() && nodes[0].stack.tcp_state(s_ok) == Some(TcpState::Established)
        },
    );
    let accepted_ok = accepted_ok.unwrap();

    // Enable TCP_NODELAY (as all TLS clients do) so multi-segment >2 KiB PQ ClientHello
    // transmits all segments without Nagle waiting on middlebox-held first-flight ACK.
    let one = 1i32.to_ne_bytes();
    node_a
        .stack
        .tcp_setsockopt(s_ok, IPPROTO_TCP, LINUX_TCP_NODELAY, &one, node_a.now_us)
        .unwrap();

    let pq_allowed = build_test_tls_client_hello("api.allowed.test", 2_100);
    assert!(pq_allowed.len() > 2048);
    tcp_send_all_pumped(
        0,
        s_ok,
        &pq_allowed,
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut allowed_peer),
    );
    let mut peer_got = Vec::new();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(3),
        |_, peer| {
            let p = peer.unwrap();
            let _ = tcp_drain_nonblocking(&p.stack, accepted_ok, p.now_us, &mut peer_got);
            peer_got.len() >= pq_allowed.len()
        },
    );
    assert_eq!(peer_got, pq_allowed);

    // 3. Direct-IP attempt to unapproved host (203.0.113.99:443) is dropped by Switch 1!
    let drops_before = sw1.stats().egress_policy_drops;
    let s_direct = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_connect(
            s_direct,
            NetSocketAddr::new(IpAddrBytes::from_v4(unapproved_ip), 443),
            node_a.now_us,
        )
        .unwrap();
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(2),
        |_, _| sw1.stats().egress_policy_drops > drops_before,
    );

    // 4a. Defense-in-depth Layer 1 (In-stack DomainGuardrail): 1-byte split PQ ClientHello for
    //     evil.denied.test on an established TCP connection to allowed_ip is blocked with EACCES!
    let s_evil_a = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_connect(
            s_evil_a,
            NetSocketAddr::new(IpAddrBytes::from_v4(allowed_ip), 443),
            node_a.now_us,
        )
        .unwrap();
    let mut accepted_evil_a = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(3),
        |nodes, peer| {
            let p = peer.unwrap();
            if accepted_evil_a.is_none()
                && let Ok((s, _)) = p.stack.tcp_accept(peer_listen)
            {
                accepted_evil_a = Some(s);
            }
            accepted_evil_a.is_some()
                && nodes[0].stack.tcp_state(s_evil_a) == Some(TcpState::Established)
        },
    );

    let pq_evil = build_test_tls_client_hello("evil.denied.test", 2_100);
    assert!(pq_evil.len() > 2048);
    let mut guardrail_blocked = false;
    for byte in pq_evil.chunks(1) {
        match node_a.stack.tcp_send(s_evil_a, byte, node_a.now_us) {
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e.0, LINUX_EACCES);
                guardrail_blocked = true;
                break;
            }
        }
    }
    assert!(
        guardrail_blocked,
        "in-stack DomainGuardrail must block 1-byte split PQ ClientHello for evil.denied.test"
    );

    // 4b. Defense-in-depth Layer 2 (Switch 1 split PQ SNI): Sandbox B has NO in-stack guardrail
    //     (simulating compromised warden), resolves api.allowed.test -> allowed_ip, establishes TCP,
    //     and sends a >2 KiB PQ ClientHello for evil.denied.test split across TCP segments ->
    //     Switch 1 reassembles and DROPS it before Edge!
    let dns_b = node_b.stack.udp_socket(AF_INET6).unwrap();
    let q_b = build_dns_query(0x2201, "api.allowed.test", DNS_TYPE_A);
    node_b
        .stack
        .udp_sendto(dns_b, &q_b, Some(dns_dst), node_b.now_us)
        .unwrap();
    pump_until(
        &mut [&mut node_b],
        &[&sw1],
        None,
        Duration::from_secs(2),
        |nodes, _| {
            nodes[0]
                .stack
                .udp_recvfrom(dns_b, &mut dns_buf, MsgFlags::EMPTY)
                .is_ok()
        },
    );

    let s_evil_b = node_b.stack.tcp_socket(AF_INET).unwrap();
    node_b
        .stack
        .tcp_connect(
            s_evil_b,
            NetSocketAddr::new(IpAddrBytes::from_v4(allowed_ip), 443),
            node_b.now_us,
        )
        .unwrap();
    let mut accepted_evil_b = None;
    pump_until(
        &mut [&mut node_b],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(3),
        |nodes, peer| {
            let p = peer.unwrap();
            if accepted_evil_b.is_none()
                && let Ok((s, _)) = p.stack.tcp_accept(peer_listen)
            {
                accepted_evil_b = Some(s);
            }
            accepted_evil_b.is_some()
                && nodes[0].stack.tcp_state(s_evil_b) == Some(TcpState::Established)
        },
    );
    let accepted_evil_b = accepted_evil_b.unwrap();

    // Enable TCP_NODELAY so small split segments hit Switch 1 individually!
    let one = 1i32.to_ne_bytes();
    node_b
        .stack
        .tcp_setsockopt(
            s_evil_b,
            IPPROTO_TCP,
            LINUX_TCP_NODELAY,
            &one,
            node_b.now_us,
        )
        .unwrap();

    let sw_drops_before_pq = sw1.stats().egress_policy_drops;
    // Start with a 1-byte TCP split at byte 0 followed by multi-segment chunks across the 2 KiB PQ ClientHello!
    let _ = node_b
        .stack
        .tcp_send(s_evil_b, &pq_evil[..1], node_b.now_us);
    pump_network_once(&mut [&mut node_b], &[&sw1], Some(&mut allowed_peer));
    for chunk in pq_evil[1..].chunks(400) {
        let _ = node_b.stack.tcp_send(s_evil_b, chunk, node_b.now_us);
        pump_network_once(&mut [&mut node_b], &[&sw1], Some(&mut allowed_peer));
    }
    pump_until(
        &mut [&mut node_b],
        &[&sw1],
        Some(&mut allowed_peer),
        Duration::from_secs(2),
        |_, _| sw1.stats().egress_policy_drops > sw_drops_before_pq,
    );

    // Peer must have received ZERO bytes of the evil ClientHello!
    let mut evil_peer_got = Vec::new();
    let _ = tcp_drain_nonblocking(
        &allowed_peer.stack,
        accepted_evil_b,
        allowed_peer.now_us,
        &mut evil_peer_got,
    );
    assert!(
        evil_peer_got.is_empty(),
        "Switch 1 must drop split PQ ClientHello for evil.denied.test before Edge/peer"
    );
}

// ============================================================================
// M6 Demo 7: Cross-Tenant Isolation, Forged Tunnel Rejection &
//            Control-Prefix Separation (`fd00:7276:0001::/48` + ControlStreamRouter)
// ============================================================================

#[test]
fn m6_demo_7_cross_tenant_isolation_and_control_prefix_separation() {
    let intra_key = [0x7Au8; 32];
    let region_id = 1u16;

    let net_100 = 100u64;
    let net_200 = 200u64;
    let a1_id = JobId::new(1, 7001); // Tenant 1, Switch 1
    let a2_id = JobId::new(1, 7002); // Tenant 1, Switch 2
    let b1_id = JobId::new(2, 7003); // Tenant 2, Switch 1
    let b2_id = JobId::new(2, 7004); // Tenant 2, Switch 2

    // 1. Spawn EdgeUdpNode + Switch 1 + Switch 2 with intra-region HMAC-SHA256.
    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            intra_region_key: Some(intra_key),
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        edge_dir.clone(),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .expect("spawn EdgeUdpNode");

    let cluster = TestCluster::new(Some(intra_key));
    let sw1 = cluster.spawn_switch(1, region_id, Some(edge.tunnel_addr()));
    let sw2 = cluster.spawn_switch(2, region_id, Some(edge.tunnel_addr()));

    let (_a1_v6, _pa1, mut node_a1) = cluster.attach_sandbox(
        &sw1,
        a1_id,
        1,
        net_100,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );
    let (_a2_v6, _pa2, mut node_a2) = cluster.attach_sandbox(
        &sw2,
        a2_id,
        1,
        net_100,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );
    let (b1_v6, _pb1, mut node_b1) = cluster.attach_sandbox(
        &sw1,
        b1_id,
        2,
        net_200,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );
    let (b2_v6, _pb2, mut node_b2) = cluster.attach_sandbox(
        &sw2,
        b2_id,
        2,
        net_200,
        PlacementEpoch(1),
        vec![],
        vec![],
        EgressPolicy::deny_all(),
        TcpConfig::default(),
    );

    edge_dir.set_location(
        a2_id,
        LookupResult::Found(SandboxLocation {
            job_id: a2_id,
            worker_id: 2,
            worker_addr: sw2.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id: net_100,
            region_id,
        }),
    );

    // 2. Same-worker cross-tenant drop: A1 (net 100) -> B1 (net 200) on Switch 1!
    let s_same_worker = node_a1.stack.tcp_socket(AF_INET6).unwrap();
    node_a1
        .stack
        .tcp_connect(
            s_same_worker,
            NetSocketAddr::v6(b1_v6.octets(), 8080),
            node_a1.now_us,
        )
        .unwrap();

    pump_until(
        &mut [&mut node_a1, &mut node_b1],
        &[&sw1],
        None,
        Duration::from_secs(2),
        |_, _| sw1.stats().cross_tenant_drops >= 1,
    );
    assert_eq!(node_b1.rx_frames_received, 0);

    // 3. Cross-worker cross-tenant drop: A1 (net 100, Switch 1) -> B2 (net 200, Switch 2)!
    let drops_before_cross = sw1.stats().cross_tenant_drops;
    let s_cross_worker = node_a1.stack.tcp_socket(AF_INET6).unwrap();
    node_a1
        .stack
        .tcp_connect(
            s_cross_worker,
            NetSocketAddr::v6(b2_v6.octets(), 8080),
            node_a1.now_us,
        )
        .unwrap();

    pump_until(
        &mut [&mut node_a1, &mut node_b2],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(2),
        |_, _| sw1.stats().cross_tenant_drops > drops_before_cross,
    );
    assert_eq!(node_b2.rx_frames_received, 0);

    // 4. Forged tunnel headers directly targeting Switch 2:
    let attacker_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let probe_v6 = build_ipv6_tcp_packet(
        node_a1.stack.identity().ipv6_addr,
        b2_v6,
        40_000,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        b"forged-cross-tenant",
    );

    // (a) Forged cross-tenant header (network_id=100 targeting B2 on net 200) -> dropped on Switch 2!
    let mut forged_tenant = Vec::new();
    let hdr_bad_net = EdgeTunnelHeader::data(
        b2_id,
        net_100,
        PlacementEpoch(1),
        region_id,
        region_id,
        EdgeTunnelFlags::NONE,
        probe_v6.len() as u32,
    );
    encode_intra_region_frame_into(
        &hdr_bad_net,
        &probe_v6,
        Some(&intra_key),
        &mut forged_tenant,
    )
    .unwrap();
    attacker_udp
        .send_to(&forged_tenant, sw2.local_tunnel_addr())
        .unwrap();

    // (b) Forged bad HMAC key -> crypto_auth_drops on Switch 2!
    let mut forged_bad_mac = Vec::new();
    let wrong_key = [0xEEu8; 32];
    let hdr_a2 = EdgeTunnelHeader::data(
        a2_id,
        net_100,
        PlacementEpoch(1),
        region_id,
        region_id,
        EdgeTunnelFlags::NONE,
        probe_v6.len() as u32,
    );
    encode_intra_region_frame_into(&hdr_a2, &probe_v6, Some(&wrong_key), &mut forged_bad_mac)
        .unwrap();
    attacker_udp
        .send_to(&forged_bad_mac, sw2.local_tunnel_addr())
        .unwrap();

    // (c) Unauthenticated peer spoofing CONTROL_ENDPOINT (even with valid HMAC!) -> dropped on Switch 2!
    let a2_ctrl_v6 = sw2.address_config().control_ipv6(a2_id);
    assert_eq!(a2_ctrl_v6, node_a2.stack.identity().control_ipv6_addr);
    let ctrl_pkt = build_ipv6_tcp_packet(
        Ipv6Addr::new(0xfd00, 0x7276, 0x0001, 0, 0, 0, 0, 1),
        a2_ctrl_v6,
        50_000,
        2222,
        1,
        0,
        tcp_flags::SYN | tcp_flags::PSH,
        65535,
        b"control-exec-frame",
    );
    let mut forged_ctrl = Vec::new();
    let hdr_forged_ctrl = EdgeTunnelHeader::data(
        a2_id,
        net_100,
        PlacementEpoch(1),
        region_id,
        region_id,
        EdgeTunnelFlags::CONTROL_ENDPOINT,
        ctrl_pkt.len() as u32,
    );
    encode_intra_region_frame_into(
        &hdr_forged_ctrl,
        &ctrl_pkt,
        Some(&intra_key),
        &mut forged_ctrl,
    )
    .unwrap();
    attacker_udp
        .send_to(&forged_ctrl, sw2.local_tunnel_addr())
        .unwrap();

    pump_until(
        &mut [&mut node_a2, &mut node_b2],
        &[&sw2],
        None,
        Duration::from_secs(2),
        |_, _| {
            sw2.stats().cross_tenant_drops >= 1
                && sw2.stats().crypto_auth_drops >= 1
                && sw2.stats().unauthenticated_control_drops >= 1
        },
    );
    assert_eq!(node_b2.rx_frames_received, 0);
    assert!(node_a2.rx_control_frames.is_empty());

    // 5. Control-prefix separation (`fd00:7276:0001::/48`):
    //    Sandbox A1 targeting A2's control IPv6 (same tenant & network!) MUST be dropped by Switch 1!
    let s_ctrl_probe = node_a1.stack.tcp_socket(AF_INET6).unwrap();
    node_a1
        .stack
        .tcp_connect(
            s_ctrl_probe,
            NetSocketAddr::v6(a2_ctrl_v6.octets(), 2222),
            node_a1.now_us,
        )
        .unwrap();

    pump_until(
        &mut [&mut node_a1, &mut node_a2],
        &[&sw1, &sw2],
        None,
        Duration::from_secs(2),
        |_, _| sw1.stats().control_prefix_drops >= 1,
    );
    assert!(node_a2.rx_control_frames.is_empty());

    // Authenticated EdgeUdpNode control packet DOES reach A2's SharedMemNicPort with CONTROL_ENDPOINT!
    edge.send_control_packet(a2_id, &ctrl_pkt)
        .expect("authenticated edge send_control_packet");
    pump_until(
        &mut [&mut node_a2],
        &[&sw2],
        None,
        Duration::from_secs(2),
        |nodes, _| {
            sw2.stats().control_endpoint_delivered == 1 && nodes[0].rx_control_frames.len() == 1
        },
    );
    assert_eq!(node_a2.rx_control_frames[0].payload, ctrl_pkt);

    // 6. Authenticated edge `ControlStreamRouter` + `WardenControlEndpoint` exec/PTY session succeeds
    //    while forged/unauthenticated tokens are rejected!
    let warden_ctrl = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        PlacementEpoch(1),
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start WardenControlEndpoint");

    let ctrl_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    ctrl_dir.set_location(
        a2_id,
        LookupResult::Found(SandboxLocation {
            job_id: a2_id,
            worker_id: 2,
            worker_addr: warden_ctrl.local_addr(),
            epoch: PlacementEpoch(1),
            network_id: net_100,
            region_id,
        }),
    );

    let auth_key = b"m6-demo7-control-stream-secret-key".to_vec();
    let ctrl_router = ControlStreamRouter::start(
        ControlRouterConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            auth_key: auth_key.clone(),
            connect_timeout: Duration::from_secs(2),
        },
        ctrl_dir,
    )
    .expect("start ControlStreamRouter");

    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let expires = now_unix_ms + 60_000;

    // Unauthenticated (wrong key) client MUST be rejected!
    let bad_token = ControlAuthToken::sign(
        b"wrong-control-key",
        0xBAD1,
        a2_id,
        1,
        expires,
        ControlStreamKind::Exec,
    );
    let mut bad_client = ResumableControlClient::new(bad_token, DEFAULT_MAX_REPLAY_BYTES);
    assert!(bad_client.connect(ctrl_router.local_addr()).is_err());

    // Authenticated client opens exec/PTY stream on A2's control IPv6 prefix and exchanges data!
    let good_token =
        ControlAuthToken::sign(&auth_key, 0xA201, a2_id, 1, expires, ControlStreamKind::Pty);
    let mut good_client = ResumableControlClient::new(good_token, DEFAULT_MAX_REPLAY_BYTES);
    let (stream_ctrl_v6, stream_epoch) = good_client
        .connect(ctrl_router.local_addr())
        .expect("authenticated control stream connect");
    assert_eq!(stream_ctrl_v6, a2_ctrl_v6);
    assert_eq!(stream_epoch, PlacementEpoch(1));

    good_client.send_bytes(b"echo hello-control\n").unwrap();
    let echoed = good_client
        .recv_exact_output(b"echo hello-control\n".len())
        .expect("receive control echo");
    assert_eq!(echoed, b"echo hello-control\n");
    assert!(ctrl_router.metrics().sessions_opened >= 1);
    assert!(ctrl_router.metrics().auth_failures >= 1);
}

#[cfg(target_os = "linux")]
fn read_linux_udp_rcvbuf_errors() -> Option<u64> {
    let snmp = std::fs::read_to_string("/proc/net/snmp").ok()?;
    let mut lines = snmp.lines();
    while let Some(header) = lines.next() {
        if let Some(hdr_rest) = header.strip_prefix("Udp:") {
            let values = lines.next()?.strip_prefix("Udp:")?;
            let col_idx = hdr_rest
                .split_whitespace()
                .position(|name| name == "RcvbufErrors")?;
            return values.split_whitespace().nth(col_idx)?.parse().ok();
        }
    }
    None
}

// ============================================================================
// Regression Test: 4 MiB Full-Duplex TCP Burst with Default Autotuned TcpConfig
// (4 MiB SO_RCVBUF / SO_SNDBUF on UdpTunnelTransport & EdgeUdpNode prevents
//  Linux 212 KiB default UDP RcvbufErrors and TCP retransmission storms)
// ============================================================================

#[test]
fn m6_regression_4mib_full_duplex_tcp_burst_zero_udp_drops_and_retransmits() {
    const BURST_BYTES: usize = 4 * 1024 * 1024;
    let intra_key = Some([0x7Au8; 32]);
    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 44);
    let peer_ip = Ipv4Addr::new(203, 0, 113, 88);
    let tenant_id = 44u64;
    let network_id = 440u64;
    let job_a = JobId::new(1, 8001);

    // Confirm we exercise unmodified TcpConfig::default() (256 KiB -> 4 MiB autotuning).
    let default_tcp = TcpConfig::default();
    assert!(default_tcp.enable_rcv_autotuning);
    assert_eq!(default_tcp.default_rcvbuf, 256 * 1024);
    assert_eq!(default_tcp.max_rcvbuf, 4 * 1024 * 1024);

    // 1. Allocate T10 egress port block and spawn EdgeUdpNode + Switch (RVTN v2 HMAC-SHA256).
    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(PortBlockAllocator::new(pool_cfg).unwrap()));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        alloc.allocate_block(PoolId::Shared, job_a, 1_000).unwrap()
    };
    let nat_block = EgressPortBlock::from_placement_u64(
        grant.to_placement_u64(),
        region_id,
        pool_cfg.port_start,
    );

    let internet_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_udp_addr = internet_udp.local_addr().unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir.clone(),
    );
    let mut edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_udp_addr),
    )
    .expect("spawn EdgeUdpNode");
    let (edge_eff_rcv, edge_eff_snd) = edge.effective_socket_buffer_sizes();
    assert!(edge_eff_rcv > 0 && edge_eff_snd > 0);

    let mut internet_peer = InternetPeerNode::new(
        peer_ip,
        internet_udp,
        edge.internet_addr(),
        TcpConfig::default(),
    );

    let cluster = TestCluster::new(intra_key);
    let sw_transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
    );
    let (sw_eff_rcv, sw_eff_snd) = sw_transport.effective_socket_buffer_sizes();
    assert!(sw_eff_rcv > 0 && sw_eff_snd > 0);
    let mut sw_cfg = SwitchConfig::new(
        1,
        region_id,
        cluster.inter_region_key,
        cluster.policy_token_key,
    );
    sw_cfg.tunnel_crypto.intra_region_key = intra_key;
    sw_cfg.edge_addrs.insert(region_id, edge.tunnel_addr());
    sw_cfg.default_edge_addr = Some(edge.tunnel_addr());
    sw_cfg.authenticated_edges.insert(edge.tunnel_addr());
    let sw1 = Switch::new(
        sw_cfg,
        sw_transport,
        Arc::clone(&cluster.locations) as Arc<dyn LocationLookup>,
        Arc::clone(&cluster.aliases) as Arc<dyn AliasDirectory>,
        Arc::clone(&cluster.upstream) as Arc<dyn UpstreamResolver>,
        Arc::clone(&cluster.clock) as Arc<dyn MonotonicClock>,
        None,
    )
    .expect("spawn switch");

    let sw_egress_block = EgressBlock {
        region_id,
        public_ipv4: shared_ip,
        port_base: grant.first_port(),
        port_len: grant.port_count,
    };
    let (_v6, port_a, mut node_a) = cluster.attach_sandbox(
        &sw1,
        job_a,
        tenant_id,
        network_id,
        PlacementEpoch(1),
        vec![sw_egress_block],
        vec![],
        EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]),
        TcpConfig::default(),
    );
    node_a.stack.add_egress_block(nat_block);

    edge_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    // 2. Establish real TCP connection (Sandbox A -> NAT -> SharedMemNicPort -> Switch -> Edge -> Peer).
    let peer_listen = internet_peer.stack.tcp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .tcp_bind(peer_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 443))
        .unwrap();
    internet_peer.stack.tcp_listen(peer_listen, 16).unwrap();

    let cli_sock = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_connect(
            cli_sock,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 443),
            node_a.now_us,
        )
        .unwrap();

    let mut peer_accepted = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1],
        Some(&mut internet_peer),
        Duration::from_secs(5),
        |nodes, peer| {
            let p = peer.unwrap();
            if peer_accepted.is_none()
                && let Ok((s, _)) = p.stack.tcp_accept(peer_listen)
            {
                peer_accepted = Some(s);
            }
            nodes[0].stack.tcp_state(cli_sock) == Some(TcpState::Established)
                && peer_accepted.is_some()
        },
    );
    let peer_sock = peer_accepted.unwrap();

    // 3. Build two distinct deterministic 4 MiB payloads for full-duplex burst verification.
    let payload_a_to_peer: Vec<u8> = (0..BURST_BYTES)
        .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) ^ (i >> 8)) as u8)
        .collect();
    let payload_peer_to_a: Vec<u8> = (0..BURST_BYTES)
        .map(|i| ((i.wrapping_mul(251).wrapping_add(93)) ^ (i >> 7)) as u8)
        .collect();

    let mut recv_at_peer = Vec::with_capacity(BURST_BYTES);
    let mut recv_at_a = Vec::with_capacity(BURST_BYTES);
    let mut sent_from_a = 0usize;
    let mut sent_from_peer = 0usize;

    let peer_rx_bytes_before = internet_peer.rx_bytes;
    let peer_tx_bytes_before = internet_peer.tx_bytes;
    #[cfg(target_os = "linux")]
    let snmp_rcvbuf_err_before = read_linux_udp_rcvbuf_errors();

    // Drive virtual clocks using real wall-clock elapsed microseconds so TCP receive-buffer
    // autotuning triggers naturally (~10 ms windows) while real loopback flight times (~100 us)
    // never spuriously trip the 200 ms RTO timer.
    let base_us = node_a.now_us.max(internet_peer.now_us);
    let burst_start = Instant::now();
    let deadline = burst_start + Duration::from_secs(30);
    let mut last_timer_poll_us = base_us;

    while recv_at_peer.len() < BURST_BYTES || recv_at_a.len() < BURST_BYTES {
        let now_us = base_us + burst_start.elapsed().as_micros() as u64;
        node_a.now_us = now_us;
        internet_peer.now_us = now_us;

        // Feed both directions aggressively to exercise full-duplex autotuned bursts.
        while sent_from_a < BURST_BYTES {
            let chunk_end = (sent_from_a + 65_536).min(BURST_BYTES);
            match node_a.stack.tcp_send(
                cli_sock,
                &payload_a_to_peer[sent_from_a..chunk_end],
                now_us,
            ) {
                Ok((n, _)) if n > 0 => sent_from_a += n,
                Ok(_) => break,
                Err(e) if e.0 == LINUX_EAGAIN => break,
                Err(e) => panic!("node_a tcp_send failed: {e:?}"),
            }
        }
        while sent_from_peer < BURST_BYTES {
            let chunk_end = (sent_from_peer + 65_536).min(BURST_BYTES);
            match internet_peer.stack.tcp_send(
                peer_sock,
                &payload_peer_to_a[sent_from_peer..chunk_end],
                now_us,
            ) {
                Ok((n, _)) if n > 0 => sent_from_peer += n,
                Ok(_) => break,
                Err(e) if e.0 == LINUX_EAGAIN => break,
                Err(e) => panic!("internet_peer tcp_send failed: {e:?}"),
            }
        }

        let mut work = 0usize;
        work += node_a.pump_tx();
        work += sw1.poll_once();
        // Drain the SharedMemNicPort RX ring completely so it stays empty ahead of the next switch RX batch.
        loop {
            let n = node_a.pump_rx(64);
            work += n;
            if n == 0 {
                break;
            }
        }
        work += internet_peer.pump();
        work += sw1.poll_once();
        loop {
            let n = node_a.pump_rx(64);
            work += n;
            if n == 0 {
                break;
            }
        }
        work += node_a.pump_tx();

        let _ = tcp_drain_nonblocking(
            &internet_peer.stack,
            peer_sock,
            internet_peer.now_us,
            &mut recv_at_peer,
        );
        let _ = tcp_drain_nonblocking(&node_a.stack, cli_sock, node_a.now_us, &mut recv_at_a);

        if now_us.saturating_sub(last_timer_poll_us) >= 1_000 {
            let _ = node_a.stack.poll_timers(now_us);
            let _ = internet_peer.stack.poll_timers(now_us);
            last_timer_poll_us = now_us;
        }

        assert!(
            Instant::now() < deadline,
            "4 MiB full-duplex TCP burst timed out: a->peer {}/{}, peer->a {}/{}",
            recv_at_peer.len(),
            BURST_BYTES,
            recv_at_a.len(),
            BURST_BYTES,
        );

        if work == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    let elapsed = burst_start.elapsed();
    let final_now_us = base_us + elapsed.as_micros() as u64;
    let a_info = node_a
        .stack
        .tcp_engine()
        .tcp_info(cli_sock, final_now_us)
        .expect("node_a tcp_info");
    let peer_info = internet_peer
        .stack
        .tcp_engine()
        .tcp_info(peer_sock, final_now_us)
        .expect("peer tcp_info");

    let wire_rx_bytes = internet_peer.rx_bytes - peer_rx_bytes_before;
    let wire_tx_bytes = internet_peer.tx_bytes - peer_tx_bytes_before;
    let total_wire_bytes = wire_rx_bytes + wire_tx_bytes;
    let total_app_bytes = (BURST_BYTES * 2) as u64;
    // Expected IPv4 (20 B) + TCP w/ TS (32 B) = 52 B per ~1,448 B MSS (~3.6% protocol headers)
    // plus pure ACKs; assert total wire bytes stay far below the old 20x (40.9 MB) storm.
    let expected_header_budget = total_app_bytes + (total_app_bytes / 10);

    #[cfg(target_os = "linux")]
    {
        let snmp_rcvbuf_err_after = read_linux_udp_rcvbuf_errors();
        let snmp_delta = match (snmp_rcvbuf_err_before, snmp_rcvbuf_err_after) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };
        eprintln!(
            "[4 MiB full-duplex burst] elapsed={elapsed:?} sw_buf=({sw_eff_rcv},{sw_eff_snd}) \
             edge_buf=({edge_eff_rcv},{edge_eff_snd}) a_retrans={} peer_retrans={} \
             a_cwnd={} peer_cwnd={} a_rcv_space={} peer_rcv_space={} \
             wire_bytes={} app_bytes={} shm_rx_drops={} snmp_udp_rcvbuf_errors_delta={:?}",
            a_info.tcpi_total_retrans,
            peer_info.tcpi_total_retrans,
            a_info.tcpi_snd_cwnd,
            peer_info.tcpi_snd_cwnd,
            a_info.tcpi_rcv_space,
            peer_info.tcpi_rcv_space,
            total_wire_bytes,
            total_app_bytes,
            port_a.stats().rx_dropped_frames,
            snmp_delta,
        );
    }

    // 100% byte-for-byte integrity across all 4 MiB in both directions.
    assert_eq!(recv_at_peer.len(), BURST_BYTES);
    assert_eq!(recv_at_a.len(), BURST_BYTES);
    assert!(
        recv_at_peer == payload_a_to_peer,
        "4 MiB sandbox->peer payload mismatch"
    );
    assert!(
        recv_at_a == payload_peer_to_a,
        "4 MiB peer->sandbox payload mismatch"
    );

    // Rock-solid deterministic zero-drop / zero-retransmit invariants.
    assert_eq!(
        port_a.stats().rx_dropped_frames,
        0,
        "expected 0 SharedMemNicPort RX ring drops"
    );
    assert_eq!(
        a_info.tcpi_total_retrans, 0,
        "expected 0 TCP retransmissions on sandbox NetStack (got {}, rto={})",
        a_info.tcpi_total_retrans, a_info.tcpi_retransmits
    );
    assert_eq!(
        peer_info.tcpi_total_retrans, 0,
        "expected 0 TCP retransmissions on peer NetStack (got {}, rto={})",
        peer_info.tcpi_total_retrans, peer_info.tcpi_retransmits
    );
    assert!(
        total_wire_bytes <= expected_header_budget,
        "unexpected wire-byte inflation: wire={total_wire_bytes} vs budget={expected_header_budget} (app={total_app_bytes})"
    );

    edge.shutdown();
}
