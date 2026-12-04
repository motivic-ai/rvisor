#![forbid(unsafe_code)]
#![cfg(unix)]

//! End-to-end M8 `RVHO` Network Handover crash-injection test suite (Issue #800).
//!
//! Exercises real `UnixSocketHandoverTransport::pair()` (`SCM_RIGHTS`), real
//! `rvisor-worker-switch::Switch` + `SharedMemNicPort` + `WardenShmNicHandle` /
//! `StandbyWardenShmNic`, `rvisor-kernel-net::NetSubsystem` / `NetStack`,
//! `TlsConnTable` / `Tls13RecordLayer`, and `#722`'s `TcpConnTable`
//! (`TableSchemaUpgrade` `V1 -> V2 -> V3`):
//!
//! 1. **Happy-path Blue -> Green live commit**: real TCP + TLS 1.3 traffic before
//!    handover, full `RVHO` handover + `#722` `V1 -> V2 -> V3` upgrade on Green,
//!    Blue retires without thawing, and Green continues exchanging TCP frames and
//!    TLS 1.3 encrypted records with the peer with zero dropped/replayed NIC frames
//!    and strictly monotonically advancing TLS 1.3 record numbers.
//! 2. **Every pre-commit `CrashPoint` & failure rollback** (all 9 pre-commit crash
//!    points, revoked `PlacementEpochFence`, incompatible build, schema downgrade, and
//!    corrupt schema digest): Green aborts cleanly without touching ring indices
//!    or TLS sequence numbers; Blue thaws with untouched source table and continues
//!    exchanging TCP + TLS 1.3 records with the peer.
//! 3. **Post-commit `CrashPoint` (`BlueAfterCommitBeforeExit`,
//!    `GreenAfterCommitBeforeAck`, `#785` `CommitReceived` single-commit boundary)**:
//!    Blue NEVER thaws once `Commit` + `CommitReceived` is crossed; Green commits
//!    and continues serving live TCP + TLS 1.3 traffic.
//! 4. **Standby guard negative test**: proves Green's staged `TlsConnTable` refuses
//!    encrypt/decrypt/KeyUpdate (`RecordLayerError::StandbyNotCommitted`) and
//!    `StandbyWardenShmNic` leaves RX/TX ring head/tail indices completely untouched
//!    while staged (both on abort -> Blue receives queued frame, and on commit ->
//!    Green receives queued frame).
//! 5. **Lock discipline (`#800`)**: verifies `held_lock_count() == 0` across all
//!    handover callbacks and rejects entry if a kernel table lock is held.

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_kernel_net::abi::AF_INET6;
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{
    DEFAULT_TCP_TABLE_CHUNK_SHIFT, EcnTelemetryV2Row, NetSchemaVersion, RttNsV3Row,
    SocketAddr as NetSocketAddr, TcpConfig, TcpConnKind, TcpConnTable, TcpSocketId,
    export_shard_to_table_v1, tcp_schema_v1,
};
use rvisor_kernel_net::tls::{
    DecryptedRecord, KeyUpdateRequest, RecordLayerError, SecretBuf, SerializableTls13State,
    Tls13CipherSuite, Tls13RecordLayer, TlsConnId, TlsConnTable,
};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{NicFrameMeta as NetMeta, VecTxSink};
use rvisor_kernel_table::{Handle, QuiescenceDomain, TableConfig, held_lock_count};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::{DEFAULT_SPIN_ITERS, NicFrameMeta as RingMeta};
use rvisor_warden::handover_transport::UnixSocketHandoverTransport;
use rvisor_warden::net_handover::{
    BlueNetHandoverConfig, BlueNetHandoverState, GreenNetHandoverConfig,
    export_tcp_table_descriptor, handover_net_blue, handover_net_green,
    register_tcp_schema_upgrades,
};
use rvisor_warden::runtime::ensure_host_initialized;
use rvisor_warden_snapshot::{
    CrashInjector, CrashPoint, HandoverError, HandoverPhase, PlacementEpochFence, SchemaRegistry,
    TableImageDescriptor,
};
use rvisor_worker_switch::{
    AliasDirectory, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    LocationLookup, ManualClock, MockUpstreamResolver, MonotonicClock, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, WardenShmNicHandle, nic_frame_from_meta, nic_frame_meta_from_header,
};

const PEER_PORT: u16 = 8443;

fn ensure_test_host() {
    let _ = ensure_host_initialized();
}

fn next_handover_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn new_switch() -> Arc<Switch> {
    Arc::new(
        Switch::new(
            SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]),
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind")),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
            Arc::new(ManualClock::new(10_000)) as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("Switch::new"),
    )
}

fn register_sandbox(sw: &Switch, job_id: JobId, nic: Arc<SharedMemNicPort>) -> Ipv6Addr {
    sw.register_sandbox(SandboxRegistration {
        job_id,
        tenant_id: 1,
        network_id: 1,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic: nic as Arc<dyn NicPort>,
        imported_state: None,
    })
    .expect("register sandbox")
}

fn next_now_us() -> u64 {
    static CLOCK_US: AtomicU64 = AtomicU64::new(10_000);
    CLOCK_US.fetch_add(1_000, Ordering::Relaxed)
}

/// Drain outbound frames from `stack` into `nic`, poll `switch`, and deliver inbound frames from
/// `nic` into `stack`. Returns total frames moved across both directions.
fn pump_endpoint(stack: &NetStack, nic: &mut WardenShmNicHandle) -> usize {
    let mut moved = 0usize;
    let now = next_now_us();

    // 1. TX: NetStack -> WardenShmNicHandle (preserving CSUM/GSO offload flags)
    let mut sink = VecTxSink::default();
    stack.drain_tx_batch(&mut sink, now);
    for frame in sink.frames {
        let ring_meta = RingMeta::new(
            frame.meta.flags,
            frame.meta.gso_mss,
            frame.bytes.len() as u32,
        );
        let nic_frame = nic_frame_from_meta(ring_meta, frame.bytes).expect("nic_frame_from_meta");
        nic.tx_send(&nic_frame).expect("nic tx_send");
        moved += 1;
    }

    // 2. RX: WardenShmNicHandle -> NetStack (preserving CSUM/GSO offload flags)
    let mut rx_frames = Vec::new();
    while let Ok(frame) = nic.try_recv() {
        rx_frames.push(frame);
    }
    if !rx_frames.is_empty() {
        let batch: Vec<(NetMeta, &[u8])> = rx_frames
            .iter()
            .map(|f| {
                let rm = nic_frame_meta_from_header(&f.header, false)
                    .expect("nic_frame_meta_from_header");
                (
                    NetMeta::new(rm.flags, rm.gso_mss, rm.payload_len),
                    f.payload.as_slice(),
                )
            })
            .collect();
        let _ = stack.process_rx_batch(&batch, next_now_us());
        moved += rx_frames.len();
    }

    moved
}

/// Synchronously drive both endpoints and the switch until quiescent.
fn pump_until_quiescent(
    sw: &Switch,
    a_stack: &NetStack,
    a_nic: &mut WardenShmNicHandle,
    b_stack: &NetStack,
    b_nic: &mut WardenShmNicHandle,
) {
    for _ in 0..64 {
        let mut activity = 0usize;
        activity += pump_endpoint(a_stack, a_nic);
        activity += pump_endpoint(b_stack, b_nic);
        let sw_moved = sw.poll_once();
        activity += sw_moved;
        activity += pump_endpoint(a_stack, a_nic);
        activity += pump_endpoint(b_stack, b_nic);
        if activity == 0 {
            break;
        }
    }
}

/// Complete live test fixture: real `Switch`, Blue sandbox (`NetSubsystem`, `WardenShmNicHandle`,
/// and `TlsConnTable`), and Peer sandbox (`NetStack`, `WardenShmNicHandle`, and
/// `Tls13RecordLayer`) with an established TCP connection and an active TLS 1.3 record session.
struct LiveNetFixture {
    switch: Arc<Switch>,
    blue_port: Arc<SharedMemNicPort>,
    blue_job: JobId,
    blue_state: BlueNetHandoverState,
    blue_tcp: TcpSocketId,
    blue_tls_id: TlsConnId,

    peer_stack: Arc<NetStack>,
    peer_nic: WardenShmNicHandle,
    peer_tcp: TcpSocketId,
    peer_tls: Tls13RecordLayer,

    quiescence: Arc<QuiescenceDomain>,
    v1_table: TcpConnTable,
    v1_handles: Vec<(u32, Handle<TcpConnKind>)>,
    v1_desc: TableImageDescriptor,
    v1_bytes: Vec<u8>,
}

impl LiveNetFixture {
    fn new(seq_base: u64) -> Self {
        ensure_test_host();

        let switch = new_switch();
        let blue_job = JobId::new(1, seq_base);
        let peer_job = JobId::new(1, seq_base + 1);

        let (blue_port_raw, mut blue_nic) = SharedMemNicPort::pair().expect("blue NIC pair");
        let blue_port = Arc::new(blue_port_raw);
        let _blue_ip = register_sandbox(&switch, blue_job, Arc::clone(&blue_port));

        let (peer_port_raw, mut peer_nic) = SharedMemNicPort::pair().expect("peer NIC pair");
        let peer_port = Arc::new(peer_port_raw);
        let peer_ip = register_sandbox(&switch, peer_job, Arc::clone(&peer_port));

        let blue_net = NetSubsystem::new_default(NetJobId::new(blue_job.shard, blue_job.sequence));
        let peer_stack = Arc::new(NetStack::new_default(NetJobId::new(
            peer_job.shard,
            peer_job.sequence,
        )));

        // Establish a real TCP connection over IPv6 through `Switch` + `SharedMemNicPort`s.
        let listener = peer_stack.tcp_socket(AF_INET6).expect("peer listener");
        peer_stack
            .tcp_bind(
                listener,
                NetSocketAddr::new(IpAddrBytes::from_v6(peer_ip), PEER_PORT),
            )
            .expect("peer bind");
        peer_stack.tcp_listen(listener, 16).expect("peer listen");

        let client = blue_net.stack().tcp_socket(AF_INET6).expect("blue socket");
        let _ = blue_net.stack().tcp_connect(
            client,
            NetSocketAddr::new(IpAddrBytes::from_v6(peer_ip), PEER_PORT),
            next_now_us(),
        );
        pump_until_quiescent(
            &switch,
            blue_net.stack(),
            &mut blue_nic,
            &peer_stack,
            &mut peer_nic,
        );

        let (peer_tcp, _) = peer_stack.tcp_accept(listener).expect("peer accept");

        // Disable Nagle on both endpoints so small back-to-back TLS 1.3 records flush immediately.
        let one = 1i32.to_ne_bytes();
        blue_net
            .stack()
            .tcp_setsockopt(
                client,
                6, /* IPPROTO_TCP */
                1, /* TCP_NODELAY */
                &one,
                next_now_us(),
            )
            .expect("blue TCP_NODELAY");
        peer_stack
            .tcp_setsockopt(
                peer_tcp,
                6, /* IPPROTO_TCP */
                1, /* TCP_NODELAY */
                &one,
                next_now_us(),
            )
            .expect("peer TCP_NODELAY");

        // Establish matching TLS 1.3 record layers:
        // Blue is server (rx=client_secret, tx=server_secret);
        // Peer is client (rx=server_secret, tx=client_secret).
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let client_secret = SecretBuf::from_slice(&[0x11u8; 32]);
        let server_secret = SecretBuf::from_slice(&[0x22u8; 32]);
        let blue_tls_state = SerializableTls13State::from_traffic_secrets(
            suite,
            &client_secret,
            &server_secret,
            0,
            0,
        );
        let peer_tls_state = SerializableTls13State::from_traffic_secrets(
            suite,
            &server_secret,
            &client_secret,
            0,
            0,
        );
        let mut blue_tls_table = TlsConnTable::new();
        let blue_tls_id = blue_tls_table
            .insert_state(blue_tls_state, false)
            .expect("insert blue tls");
        let peer_tls = Tls13RecordLayer::from_state(peer_tls_state).expect("peer tls");

        let blue_state = BlueNetHandoverState::new(blue_net, blue_tls_table, Some(blue_nic));

        let mut fixture = Self {
            switch,
            blue_port,
            blue_job,
            blue_state,
            blue_tcp: client,
            blue_tls_id,
            peer_stack,
            peer_nic,
            peer_tcp,
            peer_tls,
            quiescence: QuiescenceDomain::new(),
            v1_table: TcpConnTable::new(
                QuiescenceDomain::new(),
                NetSchemaVersion::V1,
                TableConfig {
                    chunk_shift: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
                    ..TableConfig::default()
                },
            )
            .expect("placeholder v1 table"),
            v1_handles: Vec::new(),
            v1_desc: TableImageDescriptor {
                table_name: "tcp_conn".into(),
                schema_epoch: 1,
                schema_digest: 0,
                byte_len: 0,
                fd_index: 0,
            },
            v1_bytes: Vec::new(),
        };

        // Exchange 2 pre-handover records in each direction so both TCP seq and TLS seq are > 0.
        fixture.blue_to_peer_tls(b"pre-handover-blue-0");
        fixture.blue_to_peer_tls(b"pre-handover-blue-1");
        fixture.peer_to_blue_tls(b"pre-handover-peer-0");
        fixture.peer_to_blue_tls(b"pre-handover-peer-1");

        // Export Blue's live TCP shard 0 into a real Schema V1 `TcpConnTable` image (`#722`).
        fixture.refresh_v1_table_export();
        fixture
    }

    fn refresh_v1_table_export(&mut self) {
        let snap = self.blue_state.net.stack().snapshot_transient();
        let shard_idx = snap
            .tcp
            .shards
            .iter()
            .position(|s| s.live_connections > 0)
            .expect("at least one shard has live TCP connection");
        let q = QuiescenceDomain::new();
        let mut thread = q.register();
        let cfg = TableConfig {
            chunk_shift: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
            ..TableConfig::default()
        };
        let (v1_table, v1_handles) = export_shard_to_table_v1(
            &snap.tcp.shards[shard_idx],
            Arc::clone(&q),
            &mut thread,
            cfg,
        )
        .expect("export shard to V1 TcpConnTable");
        assert!(!v1_handles.is_empty(), "expected live rows in V1 table");
        let (v1_desc, v1_bytes) =
            export_tcp_table_descriptor(&v1_table).expect("export V1 table descriptor");
        self.quiescence = q;
        self.v1_table = v1_table;
        self.v1_handles = v1_handles;
        self.v1_desc = v1_desc;
        self.v1_bytes = v1_bytes;
    }

    fn blue_to_peer_tls(&mut self, plaintext: &[u8]) {
        let expected_seq = self
            .blue_state
            .tls
            .get_state(self.blue_tls_id)
            .unwrap()
            .write_seq;
        assert_eq!(self.peer_tls.read_seq(), expected_seq);

        let wire = self
            .blue_state
            .tls
            .encrypt_app_data(self.blue_tls_id, plaintext)
            .expect("blue encrypt");
        let blue_nic = self.blue_state.nic.as_mut().expect("blue nic active");
        let (written, _) = self
            .blue_state
            .net
            .stack()
            .tcp_send(self.blue_tcp, &wire, next_now_us())
            .expect("blue tcp_send");
        assert_eq!(written, wire.len());

        pump_until_quiescent(
            &self.switch,
            self.blue_state.net.stack(),
            blue_nic,
            &self.peer_stack,
            &mut self.peer_nic,
        );

        let mut recv_buf = vec![0u8; wire.len() + 64];
        let (n, _) = self
            .peer_stack
            .tcp_recv(self.peer_tcp, &mut recv_buf, false, next_now_us())
            .expect("peer tcp_recv");
        assert_eq!(n, wire.len());
        self.peer_tls.push_rx_ciphertext(&recv_buf[..n]);
        let dec = self
            .peer_tls
            .try_decrypt_next()
            .expect("peer decrypt")
            .expect("complete TLS record");
        assert_eq!(dec, DecryptedRecord::ApplicationData(plaintext.to_vec()));
        assert_eq!(self.peer_tls.read_seq(), expected_seq + 1);
    }

    fn peer_to_blue_tls(&mut self, plaintext: &[u8]) {
        let expected_seq = self.peer_tls.write_seq();
        assert_eq!(
            self.blue_state
                .tls
                .get_state(self.blue_tls_id)
                .unwrap()
                .read_seq,
            expected_seq
        );

        let wire = self
            .peer_tls
            .encrypt_app_data(plaintext)
            .expect("peer encrypt");
        let (written, _) = self
            .peer_stack
            .tcp_send(self.peer_tcp, &wire, next_now_us())
            .expect("peer tcp_send");
        assert_eq!(written, wire.len());

        let blue_nic = self.blue_state.nic.as_mut().expect("blue nic active");
        pump_until_quiescent(
            &self.switch,
            self.blue_state.net.stack(),
            blue_nic,
            &self.peer_stack,
            &mut self.peer_nic,
        );

        let mut recv_buf = vec![0u8; wire.len() + 64];
        let (n, _) = self
            .blue_state
            .net
            .stack()
            .tcp_recv(self.blue_tcp, &mut recv_buf, false, next_now_us())
            .expect("blue tcp_recv");
        assert_eq!(n, wire.len());
        self.blue_state
            .tls
            .push_rx_ciphertext(self.blue_tls_id, &recv_buf[..n])
            .expect("blue push ciphertext");
        let dec = self
            .blue_state
            .tls
            .try_decrypt_next(self.blue_tls_id)
            .expect("blue decrypt")
            .expect("complete TLS record");
        assert_eq!(dec, DecryptedRecord::ApplicationData(plaintext.to_vec()));
        assert_eq!(
            self.blue_state
                .tls
                .get_state(self.blue_tls_id)
                .unwrap()
                .read_seq,
            expected_seq + 1
        );
    }

    fn green_to_peer_tls(
        &mut self,
        green_net: &NetSubsystem,
        green_nic: &mut WardenShmNicHandle,
        green_tls: &mut TlsConnTable,
        plaintext: &[u8],
    ) {
        let expected_seq = green_tls.get_state(self.blue_tls_id).unwrap().write_seq;
        assert_eq!(self.peer_tls.read_seq(), expected_seq);

        let wire = green_tls
            .encrypt_app_data(self.blue_tls_id, plaintext)
            .expect("green encrypt");
        let (written, _) = green_net
            .stack()
            .tcp_send(self.blue_tcp, &wire, next_now_us())
            .expect("green tcp_send");
        assert_eq!(written, wire.len());

        pump_until_quiescent(
            &self.switch,
            green_net.stack(),
            green_nic,
            &self.peer_stack,
            &mut self.peer_nic,
        );

        let mut recv_buf = vec![0u8; wire.len() + 64];
        let (n, _) = self
            .peer_stack
            .tcp_recv(self.peer_tcp, &mut recv_buf, false, next_now_us())
            .expect("peer tcp_recv");
        assert_eq!(n, wire.len());
        self.peer_tls.push_rx_ciphertext(&recv_buf[..n]);
        let dec = self
            .peer_tls
            .try_decrypt_next()
            .expect("peer decrypt post-commit")
            .expect("complete TLS record");
        assert_eq!(dec, DecryptedRecord::ApplicationData(plaintext.to_vec()));
        assert_eq!(self.peer_tls.read_seq(), expected_seq + 1);
    }

    fn peer_to_green_tls(
        &mut self,
        green_net: &NetSubsystem,
        green_nic: &mut WardenShmNicHandle,
        green_tls: &mut TlsConnTable,
        plaintext: &[u8],
    ) {
        let expected_seq = self.peer_tls.write_seq();
        assert_eq!(
            green_tls.get_state(self.blue_tls_id).unwrap().read_seq,
            expected_seq
        );

        let wire = self
            .peer_tls
            .encrypt_app_data(plaintext)
            .expect("peer encrypt");
        let (written, _) = self
            .peer_stack
            .tcp_send(self.peer_tcp, &wire, next_now_us())
            .expect("peer tcp_send");
        assert_eq!(written, wire.len());

        pump_until_quiescent(
            &self.switch,
            green_net.stack(),
            green_nic,
            &self.peer_stack,
            &mut self.peer_nic,
        );

        let mut recv_buf = vec![0u8; wire.len() + 64];
        let (n, _) = green_net
            .stack()
            .tcp_recv(self.blue_tcp, &mut recv_buf, false, next_now_us())
            .expect("green tcp_recv");
        assert_eq!(n, wire.len());
        green_tls
            .push_rx_ciphertext(self.blue_tls_id, &recv_buf[..n])
            .expect("green push ciphertext");
        let dec = green_tls
            .try_decrypt_next(self.blue_tls_id)
            .expect("green decrypt post-commit")
            .expect("complete TLS record");
        assert_eq!(dec, DecryptedRecord::ApplicationData(plaintext.to_vec()));
        assert_eq!(
            green_tls.get_state(self.blue_tls_id).unwrap().read_seq,
            expected_seq + 1
        );
    }

    fn make_green_v3_config(
        &self,
        green_build_id: u32,
        target_version: NetSchemaVersion,
    ) -> GreenNetHandoverConfig {
        let q = QuiescenceDomain::new();
        let cfg = TableConfig {
            chunk_shift: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
            ..TableConfig::default()
        };
        let target_table =
            TcpConnTable::new(q, target_version, cfg).expect("create target TcpConnTable");
        let mut registry = SchemaRegistry::new();
        register_tcp_schema_upgrades(&mut registry, DEFAULT_TCP_TABLE_CHUNK_SHIFT);

        GreenNetHandoverConfig {
            green_build_id,
            tcp_config: TcpConfig::default(),
            nic_spin_iters: DEFAULT_SPIN_ITERS,
            upgrade_net_stack_to_latest: true,
            target_tcp_table: Some(target_table),
            schema_registry: registry,
            on_staged: None,
        }
    }

    fn make_blue_config(&self, min_compatible_build: u32) -> BlueNetHandoverConfig {
        BlueNetHandoverConfig {
            build_id: 100,
            min_compatible_build,
            schema_epoch: 1,
            job_id: self.blue_job,
            placement_epoch: PlacementEpoch(7),
            handover_id: next_handover_id(),
            tcp_table_image: Some((self.v1_desc.clone(), self.v1_bytes.clone())),
        }
    }
}

// ============================================================================
// Test (a): Happy-Path Blue -> Green Live Commit + #722 V1 -> V2 -> V3 Upgrade
// ============================================================================

#[test]
fn happy_path_blue_to_green_live_commit() {
    let mut fx = LiveNetFixture::new(100);
    let pre_v1_bytes = fx.v1_bytes.clone();
    let pre_read_seq = fx
        .blue_state
        .tls
        .get_state(fx.blue_tls_id)
        .unwrap()
        .read_seq;
    let pre_write_seq = fx
        .blue_state
        .tls
        .get_state(fx.blue_tls_id)
        .unwrap()
        .write_seq;
    assert_eq!(pre_read_seq, 2);
    assert_eq!(pre_write_seq, 2);

    let (mut blue_tx, mut green_tx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let blue_cfg = fx.make_blue_config(100);
    let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
    let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));
    let blue_inj = CrashInjector::none();
    let green_inj = CrashInjector::none();

    let green_handle = thread::spawn(move || {
        handover_net_green(&mut green_tx, &mut green_fence, &green_inj, green_cfg)
    });
    let blue_res = handover_net_blue(
        &mut fx.blue_state,
        &mut blue_tx,
        &mut blue_fence,
        &blue_inj,
        blue_cfg,
    );
    let green_res = green_handle.join().expect("green thread join");

    // 1. Verify strict single-commit outcomes and lock discipline.
    assert_eq!(blue_res.outcome.final_phase, HandoverPhase::BlueExited);
    assert!(blue_res.outcome.commit_sent);
    assert!(blue_res.outcome.ack_received);
    assert!(blue_res.outcome.exited_without_thaw);
    assert!(!blue_res.outcome.guest_owned_by_blue);
    assert!(!blue_res.outcome.rolled_back);
    assert!(blue_res.outcome.error.is_none());
    assert!(fx.blue_state.retired);
    assert!(fx.blue_state.nic.is_none());
    assert!(fx.blue_state.tls.is_empty());
    assert!(blue_res.lock_checks_passed >= 3);

    assert_eq!(green_res.outcome.final_phase, HandoverPhase::Committed);
    assert!(green_res.outcome.resumed);
    assert!(green_res.outcome.guest_owned_by_green);
    assert!(green_res.outcome.ack_sent);
    assert!(!green_res.outcome.rejected);
    assert!(!green_res.aborted);
    assert!(green_res.lock_checks_passed >= 4);

    let mut committed = green_res.committed.expect("committed green state");

    // 2. Verify `#722` V1 -> V2 -> V3 schema upgrade ran on Green and preserved every row.
    assert_eq!(committed.loaded_tables.len(), 1);
    let loaded = &committed.loaded_tables[0];
    assert_eq!(loaded.table_name, "tcp_conn");
    assert_eq!(loaded.from_epoch, 1);
    assert_eq!(loaded.to_epoch, 3);
    assert!(loaded.upgraded);

    let green_v3_table = committed.tcp_table.as_ref().expect("green V3 TcpConnTable");
    let v1_thread = fx.quiescence.register();
    for &(_slot_idx, handle) in &fx.v1_handles {
        let src_tuple = fx.v1_table.read_conn_tuple(handle, &v1_thread).unwrap();
        let src_hot = fx.v1_table.read_tcp_hot(handle).unwrap();
        let src_warm = fx.v1_table.read_sack_cubic_rack(handle).unwrap();

        let green_q = QuiescenceDomain::new();
        let green_thread = green_q.register();
        let dst_tuple = green_v3_table
            .read_conn_tuple(handle, &green_thread)
            .expect("v3 tuple");
        let dst_hot = green_v3_table.read_tcp_hot(handle).expect("v3 hot");
        let dst_ecn = green_v3_table.read_ecn_v2(handle).expect("v3 ecn_v2");
        let dst_rtt = green_v3_table.read_rtt_v3(handle).expect("v3 rtt_ns_v3");

        assert_eq!(dst_tuple, src_tuple);
        assert_eq!(dst_hot, src_hot);
        assert_eq!(dst_ecn, EcnTelemetryV2Row::default());
        assert_eq!(
            dst_rtt,
            RttNsV3Row {
                srtt_ns: u64::from(src_hot.srtt_us) * 1_000,
                rttvar_ns: u64::from(src_hot.rttvar_us) * 1_000,
                min_rtt_ns: u64::from(src_warm.rack_min_rtt_us) * 1_000,
                rto_ns: u64::from(src_hot.rto_us) * 1_000,
            }
        );
    }
    assert_eq!(fx.v1_bytes, pre_v1_bytes);
    assert_eq!(
        committed.net.stack().schema_version(),
        (NetSchemaVersion::V3, true)
    );

    // 3. Verify Green continues exchanging live TCP + TLS 1.3 records with Peer seamlessly:
    //    zero replayed/dropped NIC frames and zero reused TLS 1.3 record numbers!
    assert_eq!(committed.tls.is_standby(fx.blue_tls_id), Some(false));
    assert_eq!(
        committed.tls.get_state(fx.blue_tls_id).unwrap().read_seq,
        pre_read_seq
    );
    assert_eq!(
        committed.tls.get_state(fx.blue_tls_id).unwrap().write_seq,
        pre_write_seq
    );

    let mut green_nic = committed.nic.take().expect("committed green NIC");
    fx.green_to_peer_tls(
        &committed.net,
        &mut green_nic,
        &mut committed.tls,
        b"post-commit-green-to-peer-0",
    );
    fx.green_to_peer_tls(
        &committed.net,
        &mut green_nic,
        &mut committed.tls,
        b"post-commit-green-to-peer-1",
    );
    fx.peer_to_green_tls(
        &committed.net,
        &mut green_nic,
        &mut committed.tls,
        b"post-commit-peer-to-green-0",
    );
    fx.peer_to_green_tls(
        &committed.net,
        &mut green_nic,
        &mut committed.tls,
        b"post-commit-peer-to-green-1",
    );

    assert_eq!(committed.tls.get_state(fx.blue_tls_id).unwrap().read_seq, 4);
    assert_eq!(
        committed.tls.get_state(fx.blue_tls_id).unwrap().write_seq,
        4
    );
    assert_eq!(fx.peer_tls.read_seq(), 4);
    assert_eq!(fx.peer_tls.write_seq(), 4);
}

// ============================================================================
// Test (b): Every Pre-Commit CrashPoint & Failure Rollback
// ============================================================================

#[test]
fn pre_commit_crash_points_rollback_cleanly() {
    let pre_commit_points: Vec<CrashPoint> = CrashPoint::ALL
        .into_iter()
        .filter(|p| !p.is_post_commit())
        .collect();
    assert_eq!(pre_commit_points.len(), 9);

    for (idx, crash_point) in pre_commit_points.into_iter().enumerate() {
        let mut fx = LiveNetFixture::new(200 + (idx as u64) * 10);
        let pre_v1_bytes = fx.v1_bytes.clone();
        let pre_rx_cursor = fx.blue_state.nic.as_ref().unwrap().rx_consumer_idx();
        let pre_read_seq = fx
            .blue_state
            .tls
            .get_state(fx.blue_tls_id)
            .unwrap()
            .read_seq;
        let pre_write_seq = fx
            .blue_state
            .tls
            .get_state(fx.blue_tls_id)
            .unwrap()
            .write_seq;

        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let blue_cfg = fx.make_blue_config(100);
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let injector = CrashInjector::at(crash_point);
        let green_inj = injector.clone();

        let green_handle = thread::spawn(move || {
            handover_net_green(&mut green_tx, &mut green_fence, &green_inj, green_cfg)
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &injector,
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green thread join");

        // Green MUST NOT resume; Blue MUST keep ownership and thaw cleanly!
        assert!(
            !green_res.outcome.resumed && !green_res.outcome.guest_owned_by_green,
            "Green resumed on pre-commit crash {crash_point:?}"
        );
        assert!(
            green_res.committed.is_none(),
            "Green produced committed state on pre-commit crash {crash_point:?}"
        );
        assert!(
            blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.commit_sent,
            "Blue lost ownership on pre-commit crash {crash_point:?}"
        );
        assert!(!fx.blue_state.retired, "Blue retired on {crash_point:?}");
        assert!(
            !fx.blue_state.quiesced,
            "Blue left quiesced on {crash_point:?}"
        );
        assert!(
            fx.blue_state.nic.is_some(),
            "Blue lost NIC on {crash_point:?}"
        );

        // Ring cursor, TLS sequence counters, and V1 table image MUST be untouched!
        assert_eq!(
            fx.blue_state.nic.as_ref().unwrap().rx_consumer_idx(),
            pre_rx_cursor,
            "RX ring cursor mutated on {crash_point:?}"
        );
        assert_eq!(
            fx.blue_state
                .tls
                .get_state(fx.blue_tls_id)
                .unwrap()
                .read_seq,
            pre_read_seq,
            "TLS read_seq mutated on {crash_point:?}"
        );
        assert_eq!(
            fx.blue_state
                .tls
                .get_state(fx.blue_tls_id)
                .unwrap()
                .write_seq,
            pre_write_seq,
            "TLS write_seq mutated on {crash_point:?}"
        );
        assert_eq!(fx.v1_bytes, pre_v1_bytes);
        assert_eq!(
            fx.v1_table.table.dump_full().expect("v1 table untouched"),
            pre_v1_bytes
        );

        // Blue resumes exchanging TCP + TLS 1.3 records with Peer seamlessly!
        fx.blue_to_peer_tls(b"post-rollback-blue-to-peer");
        fx.peer_to_blue_tls(b"post-rollback-peer-to-blue");
    }
}

#[test]
fn revoked_lease_fence_and_rejection_rollback_cleanly() {
    // 1. Revoked PlacementEpochFence on Blue -> clean Blue rollback, Green aborts.
    {
        let mut fx = LiveNetFixture::new(400);
        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let blue_cfg = fx.make_blue_config(100);
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        blue_fence.revoke();
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));

        let green_handle = thread::spawn(move || {
            handover_net_green(
                &mut green_tx,
                &mut green_fence,
                &CrashInjector::none(),
                green_cfg,
            )
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green join");

        assert!(matches!(
            blue_res.outcome.error,
            Some(HandoverError::PlacementEpochFenceRevoked)
        ));
        assert!(blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.commit_sent);
        assert!(!green_res.outcome.resumed && green_res.committed.is_none());
        fx.blue_to_peer_tls(b"after-revoked-blue-fence");
        fx.peer_to_blue_tls(b"after-revoked-blue-fence-reply");
    }

    // 2. Incompatible build (`min_compatible_build = 300 > green_build_id = 200`) -> Green rejects.
    {
        let mut fx = LiveNetFixture::new(410);
        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let blue_cfg = fx.make_blue_config(300);
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));

        let green_handle = thread::spawn(move || {
            handover_net_green(
                &mut green_tx,
                &mut green_fence,
                &CrashInjector::none(),
                green_cfg,
            )
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green join");

        assert!(green_res.outcome.rejected);
        assert!(matches!(
            green_res.outcome.error,
            Some(HandoverError::IncompatibleBuild {
                required: 300,
                current: 200
            })
        ));
        assert!(matches!(
            blue_res.outcome.error,
            Some(HandoverError::RejectedByPeer(_))
        ));
        assert!(blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.commit_sent);
        fx.blue_to_peer_tls(b"after-incompatible-build-reject");
        fx.peer_to_blue_tls(b"after-incompatible-build-reply");
    }

    // 3. Schema digest mismatch -> Green rejects before `Ready`, Blue rolls back cleanly.
    {
        let mut fx = LiveNetFixture::new(420);
        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let mut blue_cfg = fx.make_blue_config(100);
        blue_cfg.tcp_table_image.as_mut().unwrap().0.schema_digest ^= 0xDEAD_BEEF;
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));

        let green_handle = thread::spawn(move || {
            handover_net_green(
                &mut green_tx,
                &mut green_fence,
                &CrashInjector::none(),
                green_cfg,
            )
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green join");

        assert!(green_res.outcome.rejected);
        assert!(matches!(
            green_res.outcome.error,
            Some(HandoverError::SchemaDigestMismatch { .. })
        ));
        assert!(blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.commit_sent);
        fx.blue_to_peer_tls(b"after-schema-digest-reject");
        fx.peer_to_blue_tls(b"after-schema-digest-reply");
    }

    // 4. Schema downgrade rejection (V3 source -> V1 Green target) -> Green rejects, Blue thaws.
    {
        let mut fx = LiveNetFixture::new(430);
        let q = QuiescenceDomain::new();
        let cfg = TableConfig {
            chunk_shift: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
            ..TableConfig::default()
        };
        let v3_table = TcpConnTable::new(q, NetSchemaVersion::V3, cfg).expect("v3 table");
        let (v3_desc, v3_bytes) = export_tcp_table_descriptor(&v3_table).expect("v3 export");

        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let mut blue_cfg = fx.make_blue_config(100);
        blue_cfg.tcp_table_image = Some((v3_desc, v3_bytes));
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V1);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));

        let green_handle = thread::spawn(move || {
            handover_net_green(
                &mut green_tx,
                &mut green_fence,
                &CrashInjector::none(),
                green_cfg,
            )
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green join");

        assert!(green_res.outcome.rejected);
        assert!(!green_res.outcome.resumed);
        assert!(blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.commit_sent);
        fx.blue_to_peer_tls(b"after-schema-downgrade-reject");
        fx.peer_to_blue_tls(b"after-schema-downgrade-reply");
    }
}

// ============================================================================
// Test (c): Post-Commit CrashPoints (`#785` Single-Commit Boundary)
// ============================================================================

#[test]
fn post_commit_crash_points_single_commit_boundary() {
    for (idx, crash_point) in [
        CrashPoint::BlueAfterCommitBeforeExit,
        CrashPoint::GreenAfterCommitBeforeAck,
    ]
    .into_iter()
    .enumerate()
    {
        let mut fx = LiveNetFixture::new(500 + (idx as u64) * 10);
        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let blue_cfg = fx.make_blue_config(100);
        let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let injector = CrashInjector::at(crash_point);
        let green_inj = injector.clone();

        let green_handle = thread::spawn(move || {
            handover_net_green(&mut green_tx, &mut green_fence, &green_inj, green_cfg)
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &injector,
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green thread join");

        // Once Commit + CommitReceived crosses, Blue MUST NEVER thaw and Green MUST commit!
        assert!(
            blue_res.outcome.commit_sent,
            "Blue must have crossed CommitSent on {crash_point:?}"
        );
        assert!(
            blue_res.outcome.exited_without_thaw && !blue_res.outcome.guest_owned_by_blue,
            "Blue must exit without thawing on {crash_point:?}"
        );
        assert!(
            !blue_res.outcome.rolled_back,
            "Blue must NOT roll back on {crash_point:?}"
        );
        assert!(fx.blue_state.retired && fx.blue_state.nic.is_none());

        assert!(
            green_res.outcome.resumed && green_res.outcome.guest_owned_by_green,
            "Green must own guest on {crash_point:?}"
        );
        let mut committed = green_res.committed.expect("committed green state");
        let mut green_nic = committed.nic.take().expect("committed green NIC");

        // Green continues live TCP + TLS 1.3 exchange with Peer seamlessly!
        fx.green_to_peer_tls(
            &committed.net,
            &mut green_nic,
            &mut committed.tls,
            b"post-commit-crash-green-tx",
        );
        fx.peer_to_green_tls(
            &committed.net,
            &mut green_nic,
            &mut committed.tls,
            b"post-commit-crash-peer-tx",
        );
    }
}

// ============================================================================
// Test (d): Standby Guard Negative Test (TLS + NIC Ring Indices Untouched)
// ============================================================================

#[test]
fn standby_guards_reject_traffic_and_preserve_ring_indices() {
    // Run twice: once aborting before Commit (Blue receives the queued frame),
    // and once committing (Green receives the queued frame).
    for should_commit in [false, true] {
        let mut fx = LiveNetFixture::new(if should_commit { 610 } else { 600 });

        // Queue a real encrypted TLS 1.3 TCP frame from Peer into Blue's switch RX ring
        // BEFORE handover starts, WITHOUT letting Blue's NetStack consume it yet!
        let queued_plaintext = if should_commit {
            b"in-flight-queued-for-green".as_slice()
        } else {
            b"in-flight-queued-for-blue-rollback".as_slice()
        };
        let expected_seq = fx.peer_tls.write_seq();
        let queued_wire = fx
            .peer_tls
            .encrypt_app_data(queued_plaintext)
            .expect("peer encrypt queued");
        fx.peer_stack
            .tcp_send(fx.peer_tcp, &queued_wire, next_now_us())
            .expect("peer tcp_send queued");
        // Push peer TX into switch and forward into Blue's RX ring, without polling Blue's NIC!
        pump_endpoint(&fx.peer_stack, &mut fx.peer_nic);
        fx.switch.poll_once();

        let rx_consumer_before = fx.blue_state.nic.as_ref().unwrap().rx_consumer_idx();
        let rx_producer_before = fx.blue_port.rx_producer_idx();
        assert!(
            rx_producer_before > rx_consumer_before,
            "expected at least one unconsumed frame sitting in Blue's RX ring"
        );

        let tls_id = fx.blue_tls_id;
        let pre_read_seq = fx.blue_state.tls.get_state(tls_id).unwrap().read_seq;
        let pre_write_seq = fx.blue_state.tls.get_state(tls_id).unwrap().write_seq;
        let blue_port_check = Arc::clone(&fx.blue_port);

        let mut green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);
        green_cfg.on_staged = Some(Box::new(move |staged| {
            // 1. Standby `TlsConnTable` MUST refuse encrypt, decrypt, and KeyUpdate!
            assert_eq!(staged.tls.is_standby(tls_id), Some(true));
            assert_eq!(
                staged.tls.encrypt_app_data(tls_id, b"forbidden-in-standby"),
                Err(RecordLayerError::StandbyNotCommitted)
            );
            assert_eq!(
                staged
                    .tls
                    .initiate_key_update(tls_id, KeyUpdateRequest::UpdateNotRequested),
                Err(RecordLayerError::StandbyNotCommitted)
            );
            staged
                .tls
                .push_rx_ciphertext(tls_id, &[23, 3, 3, 0, 20, 0, 0, 0, 0, 0])
                .expect("push_rx_ciphertext allowed in standby");
            assert_eq!(
                staged.tls.try_decrypt_next(tls_id),
                Err(RecordLayerError::StandbyNotCommitted)
            );
            // Clear the dummy staged ciphertext we pushed for the negative check.
            let _ = staged.tls.take_buffered_rx_ciphertext(tls_id);

            // Sequence numbers MUST NOT have advanced!
            let st = staged.tls.get_state(tls_id).unwrap();
            assert_eq!(st.read_seq, pre_read_seq);
            assert_eq!(st.write_seq, pre_write_seq);

            // 2. `StandbyWardenShmNic` MUST leave RX ring head/tail indices completely untouched!
            assert!(staged.standby_nic.is_some());
            assert_eq!(blue_port_check.rx_producer_idx(), rx_producer_before);
            Ok(())
        }));

        let (mut blue_tx, mut green_tx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let blue_cfg = fx.make_blue_config(100);
        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));
        let injector = if should_commit {
            CrashInjector::none()
        } else {
            CrashInjector::at(CrashPoint::GreenAfterReadyBeforeCommit)
        };
        let green_inj = injector.clone();

        let green_handle = thread::spawn(move || {
            handover_net_green(&mut green_tx, &mut green_fence, &green_inj, green_cfg)
        });
        let blue_res = handover_net_blue(
            &mut fx.blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &injector,
            blue_cfg,
        );
        let green_res = green_handle.join().expect("green join");

        if should_commit {
            assert!(blue_res.outcome.commit_sent && fx.blue_state.retired);
            let mut committed = green_res.committed.expect("green committed");
            let mut green_nic = committed.nic.take().expect("green NIC");
            // Ring consumer cursor is still at `rx_consumer_before`; now Green consumes the
            // exact queued frame with zero loss and zero replay!
            assert_eq!(green_nic.rx_consumer_idx(), rx_consumer_before);
            pump_until_quiescent(
                &fx.switch,
                committed.net.stack(),
                &mut green_nic,
                &fx.peer_stack,
                &mut fx.peer_nic,
            );
            let mut recv_buf = vec![0u8; queued_wire.len() + 64];
            let (n, _) = committed
                .net
                .stack()
                .tcp_recv(fx.blue_tcp, &mut recv_buf, false, next_now_us())
                .expect("green recv queued");
            assert_eq!(n, queued_wire.len());
            committed
                .tls
                .push_rx_ciphertext(tls_id, &recv_buf[..n])
                .expect("green push queued");
            let dec = committed
                .tls
                .try_decrypt_next(tls_id)
                .expect("green decrypt queued")
                .expect("complete TLS record");
            assert_eq!(
                dec,
                DecryptedRecord::ApplicationData(queued_plaintext.to_vec())
            );
            assert_eq!(
                committed.tls.get_state(tls_id).unwrap().read_seq,
                expected_seq + 1
            );
        } else {
            assert!(!green_res.outcome.resumed && green_res.aborted);
            assert!(blue_res.outcome.guest_owned_by_blue && !fx.blue_state.retired);
            let blue_nic = fx.blue_state.nic.as_mut().expect("blue NIC retained");
            // Ring consumer cursor is still untouched; Blue consumes the exact queued frame!
            assert_eq!(blue_nic.rx_consumer_idx(), rx_consumer_before);
            pump_until_quiescent(
                &fx.switch,
                fx.blue_state.net.stack(),
                blue_nic,
                &fx.peer_stack,
                &mut fx.peer_nic,
            );
            let mut recv_buf = vec![0u8; queued_wire.len() + 64];
            let (n, _) = fx
                .blue_state
                .net
                .stack()
                .tcp_recv(fx.blue_tcp, &mut recv_buf, false, next_now_us())
                .expect("blue recv queued");
            assert_eq!(n, queued_wire.len());
            fx.blue_state
                .tls
                .push_rx_ciphertext(tls_id, &recv_buf[..n])
                .expect("blue push queued");
            let dec = fx
                .blue_state
                .tls
                .try_decrypt_next(tls_id)
                .expect("blue decrypt queued")
                .expect("complete TLS record");
            assert_eq!(
                dec,
                DecryptedRecord::ApplicationData(queued_plaintext.to_vec())
            );
            assert_eq!(
                fx.blue_state.tls.get_state(tls_id).unwrap().read_seq,
                expected_seq + 1
            );
        }
    }
}

// ============================================================================
// Test (e): Lock Discipline (`held_lock_count() == 0` Across Handover I/O)
// ============================================================================

#[test]
fn lock_discipline_rejects_held_kernel_lock_before_handover_io() {
    let mut fx = LiveNetFixture::new(700);
    assert_eq!(held_lock_count(), 0);
    assert_eq!(fx.v1_table.table.schema_descriptor(), tcp_schema_v1());

    // Acquire a real `rvisor-kernel-table` row lock so `held_lock_count() == 1`, and verify
    // `handover_net_blue` refuses to perform any transport I/O while a lock is held.
    let handle = fx.v1_handles[0].1;
    let row_guard = fx
        .v1_table
        .row_lock
        .read(&fx.v1_table.table, handle)
        .expect("acquire row lock");
    assert_eq!(held_lock_count(), 1);

    let (mut blue_tx, _green_tx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let blue_cfg = fx.make_blue_config(100);
    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(7));
    let rejected = handover_net_blue(
        &mut fx.blue_state,
        &mut blue_tx,
        &mut blue_fence,
        &CrashInjector::none(),
        blue_cfg,
    );
    assert!(
        matches!(
            rejected.outcome.error,
            Some(HandoverError::Callback(ref msg)) if msg.contains("lock discipline violation")
        ),
        "expected lock discipline violation error, got {:?}",
        rejected.outcome.error
    );
    assert!(rejected.outcome.guest_owned_by_blue && !rejected.outcome.commit_sent);

    drop(row_guard);
    assert_eq!(held_lock_count(), 0);

    // Now run a clean handover with `held_lock_count() == 0` and verify all lock-discipline
    // checkpoints pass on both Blue and Green.
    let (mut blue_tx2, mut green_tx2) =
        UnixSocketHandoverTransport::pair().expect("transport pair");
    let blue_cfg2 = fx.make_blue_config(100);
    let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);
    let mut blue_fence2 = PlacementEpochFence::new(PlacementEpoch(7));
    let mut green_fence = PlacementEpochFence::new(PlacementEpoch(7));
    let green_handle = thread::spawn(move || {
        handover_net_green(
            &mut green_tx2,
            &mut green_fence,
            &CrashInjector::none(),
            green_cfg,
        )
    });
    let blue_res = handover_net_blue(
        &mut fx.blue_state,
        &mut blue_tx2,
        &mut blue_fence2,
        &CrashInjector::none(),
        blue_cfg2,
    );
    let green_res = green_handle.join().expect("green join");

    assert_eq!(held_lock_count(), 0);
    assert!(blue_res.outcome.commit_sent);
    assert!(green_res.outcome.resumed);
    assert!(
        blue_res.lock_checks_passed >= 3,
        "expected >= 3 Blue lock checks, got {}",
        blue_res.lock_checks_passed
    );
    assert!(
        green_res.lock_checks_passed >= 4,
        "expected >= 4 Green lock checks, got {}",
        green_res.lock_checks_passed
    );
}

// ============================================================================
// Test (f): Blue Waker Restoration on Pre-Commit Rollback
// ============================================================================

#[test]
fn rollback_restores_and_pokes_blue_tx_and_timer_wakers() {
    use std::sync::atomic::AtomicUsize;

    let mut fx = LiveNetFixture::new(800);

    let tx_wakes = Arc::new(AtomicUsize::new(0));
    let timer_wakes = Arc::new(AtomicUsize::new(0));
    let tx_wakes_cb = Arc::clone(&tx_wakes);
    let timer_wakes_cb = Arc::clone(&timer_wakes);
    fx.blue_state.net.set_tx_waker(Some(Arc::new(move || {
        tx_wakes_cb.fetch_add(1, Ordering::SeqCst);
    })));
    fx.blue_state.net.set_timer_waker(Some(Arc::new(move || {
        timer_wakes_cb.fetch_add(1, Ordering::SeqCst);
    })));

    // Queue an outbound TCP segment on Blue without pumping so both `has_pending_tx()` and
    // `next_timer_deadline_us().is_some()` are true entering handover.
    let pending_wire = fx
        .blue_state
        .tls
        .encrypt_app_data(fx.blue_tls_id, b"pending-across-rollback")
        .expect("blue encrypt");
    let (sent, _) = fx
        .blue_state
        .net
        .stack()
        .tcp_send(fx.blue_tcp, &pending_wire, next_now_us())
        .expect("blue tcp_send");
    assert_eq!(sent, pending_wire.len());
    assert!(fx.blue_state.net.stack().has_pending_tx());
    assert!(fx.blue_state.net.next_timer_deadline_us().is_some());

    // Reset counters immediately before handover; `blue::prepare` clears both wakers and
    // `thaw_on_rollback` must restore AND poke them since TX frames and timers are pending.
    tx_wakes.store(0, Ordering::SeqCst);
    timer_wakes.store(0, Ordering::SeqCst);

    let (mut blue_tx, mut green_tx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let blue_cfg = fx.make_blue_config(100);
    let green_cfg = fx.make_green_v3_config(200, NetSchemaVersion::V3);
    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(9));
    let mut green_fence = PlacementEpochFence::new(PlacementEpoch(9));

    let green_handle = thread::spawn(move || {
        handover_net_green(
            &mut green_tx,
            &mut green_fence,
            &CrashInjector::at(CrashPoint::GreenAfterUpgradeBeforeReady),
            green_cfg,
        )
    });
    let blue_res = handover_net_blue(
        &mut fx.blue_state,
        &mut blue_tx,
        &mut blue_fence,
        &CrashInjector::none(),
        blue_cfg,
    );
    let green_res = green_handle.join().expect("green join");

    assert!(blue_res.outcome.guest_owned_by_blue && !fx.blue_state.retired);
    assert!(!fx.blue_state.quiesced);
    assert!(!green_res.outcome.resumed && green_res.aborted);

    // 1. Both wakers were poked during `thaw_on_rollback` for the already-pending TX & timer.
    assert!(
        tx_wakes.load(Ordering::SeqCst) >= 1,
        "expected tx_waker to be poked on rollback when TX frames are pending"
    );
    assert!(
        timer_wakes.load(Ordering::SeqCst) >= 1,
        "expected timer_waker to be poked on rollback when TCP timers are armed"
    );

    // 2. Drain the pending segment so the peer receives it and the stack becomes quiescent.
    let blue_nic = fx.blue_state.nic.as_mut().expect("blue NIC retained");
    pump_until_quiescent(
        &fx.switch,
        fx.blue_state.net.stack(),
        blue_nic,
        &fx.peer_stack,
        &mut fx.peer_nic,
    );
    let mut peer_buf = vec![0u8; pending_wire.len() + 64];
    let (n, _) = fx
        .peer_stack
        .tcp_recv(fx.peer_tcp, &mut peer_buf, false, next_now_us())
        .expect("peer recv pending");
    assert_eq!(n, pending_wire.len());
    fx.peer_tls.push_rx_ciphertext(&peer_buf[..n]);
    assert_eq!(
        fx.peer_tls.try_decrypt_next().expect("peer decrypt"),
        Some(DecryptedRecord::ApplicationData(
            b"pending-across-rollback".to_vec()
        ))
    );

    // 3. Prove the restored wakers remain installed on `NetSubsystem` and actually fire on
    //    subsequent live dataplane activity after rollback (no stalled `WardenShmNicPump`).
    //    Flush any residual delayed-ACK timer on both stacks so the peer's ACK
    //    disarms Blue's RTO and `park_timers()` parks at `None` (`u64::MAX`).
    let flush_now = next_now_us() + 100_000;
    let _ = fx.peer_stack.poll_timers(flush_now);
    let _ = fx.blue_state.net.stack().poll_timers(flush_now);
    let blue_nic = fx.blue_state.nic.as_mut().expect("blue NIC retained");
    pump_until_quiescent(
        &fx.switch,
        fx.blue_state.net.stack(),
        blue_nic,
        &fx.peer_stack,
        &mut fx.peer_nic,
    );
    tx_wakes.store(0, Ordering::SeqCst);
    timer_wakes.store(0, Ordering::SeqCst);
    assert_eq!(
        fx.blue_state.net.park_timers(),
        None,
        "expected no armed TCP timers once quiescent"
    );

    let after_wire = fx
        .blue_state
        .tls
        .encrypt_app_data(fx.blue_tls_id, b"post-rollback-waker-check")
        .expect("blue encrypt after rollback");
    let (sent2, _) = fx
        .blue_state
        .net
        .stack()
        .tcp_send(fx.blue_tcp, &after_wire, next_now_us())
        .expect("blue tcp_send after rollback");
    assert_eq!(sent2, after_wire.len());

    // `process_nic_rx(&[])` invokes `NetSubsystem::maybe_wake_tx()` without expiring
    // synthetic-clock timers, firing both the restored `tx_waker` and `timer_waker`.
    fx.blue_state.net.process_nic_rx(&[]);
    assert!(
        tx_wakes.load(Ordering::SeqCst) >= 1,
        "expected restored tx_waker to fire on post-rollback TX activity"
    );
    assert!(
        timer_wakes.load(Ordering::SeqCst) >= 1,
        "expected restored timer_waker to fire on post-rollback timer arming"
    );
}
